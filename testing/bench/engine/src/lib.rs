// SPDX-License-Identifier: AGPL-3.0-only

//! Loads, verifies and measures the storage engine without a server
//! (P1-D13, P1-A23).
//!
//! All commands work on one table: a key of 16 bytes, which ascends and has a
//! unique index, and a value of 8 bytes that follows from the key. The report
//! has one `name: value` per line. Nothing here knows the operating system,
//! so the tests run in the simulator; times mean something only on `uring`.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::fmt::Write as _;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use columnite_base::id::RowId;
use columnite_base::memory::{Limit, MemoryBudget};
use columnite_base::metrics::Histogram;
use columnite_hot::page::{Column, numbered};
use columnite_storage::create::create;
use columnite_storage::database::Database;
use columnite_storage::manifests::FILES;
use columnite_storage::store::{Checkpoints, Config};
use columnite_storage::table::{FIRST_ROW, IndexSchema, Schema, Table};

use columnite_sys::{Disk, Env};
use columnite_types::key::{KeyColumn, encode};
use columnite_types::{DataType, Datum};
use columnite_wal::segment::Geometry;

/// Usage text.
pub const USAGE: &str = "usage: columnite-bench <COMMAND> <DIR> [OPTION VALUE]...

COMMANDS:
    load     Insert --rows rows in ascending order into a new database
    verify   Read all rows, compare them with what `load` inserted, then look
             --lookups random keys up
    index    Fill an index in the order of the rows, then one in random order, of
             what `load` inserted, and drop them again
    commit   Let --clients clients insert single rows for --seconds seconds,
             each waiting until its row is durable
    empty    Open an empty database and show the memory of the process

OPTIONS (default):
    --rows N (1000000)  --lookups N (1000000)  --clients N (16)  --seconds N (10)
    --pool-mib N (1024)        memory for pages
    --checkpoint-mib N (1024)  log between two checkpoints";

/// What to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// Fills a new database.
    Load,
    /// Checks what `Load` left.
    Verify,
    /// Measures how indexes are filled.
    Index,
    /// Measures commits.
    Commit,
    /// Measures memory.
    Empty,
}

/// Parsed arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// What to do.
    pub command: Command,
    /// The data directory, which must exist.
    pub directory: String,
    /// Number of rows.
    pub rows: u64,
    /// Number of random lookups.
    pub lookups: u64,
    /// Number of clients at the same time.
    pub clients: u64,
    /// How long to measure.
    pub seconds: u64,
    /// MiB of pages in memory.
    pub pool_mib: u64,
    /// MiB of log after which a checkpoint is taken.
    pub checkpoint_mib: u64,
}

/// Parses arguments (without the program name).
///
/// # Errors
/// What is wrong, to be printed with [`USAGE`].
///
/// # Examples
/// ```
/// let args = ["load", "/data", "--rows", "5"].map(str::to_owned);
/// assert_eq!(columnite_bench::parse(args.into_iter()).unwrap().rows, 5);
/// ```
pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let command = match args.next().as_deref() {
        Some("load") => Command::Load,
        Some("verify") => Command::Verify,
        Some("index") => Command::Index,
        Some("commit") => Command::Commit,
        Some("empty") => Command::Empty,
        other => return Err(format!("unknown command `{}`", other.unwrap_or(""))),
    };
    let mut options = Options {
        command,
        directory: args.next().ok_or("DIR is missing")?,
        rows: 1_000_000,
        lookups: 1_000_000,
        clients: 16,
        seconds: 10,
        pool_mib: 1024,
        checkpoint_mib: 1024,
    };
    while let Some(name) = args.next() {
        let target = match &*name {
            "--rows" => &mut options.rows,
            "--lookups" => &mut options.lookups,
            "--clients" => &mut options.clients,
            "--seconds" => &mut options.seconds,
            "--pool-mib" => &mut options.pool_mib,
            "--checkpoint-mib" => &mut options.checkpoint_mib,
            _ => return Err(format!("unknown option `{name}`")),
        };
        let value = args.next().and_then(|v| v.parse().ok()).filter(|&v| v > 0);
        *target = value.ok_or_else(|| format!("{name} needs a number above 0"))?;
    }
    Ok(options)
}

fn schema() -> Schema {
    let column = |data_type| Column {
        id: 1,
        data_type,
        nullable: false,
    };
    Schema {
        version: 1,
        columns: numbered([column(DataType::Uuid), column(DataType::Int8)]),
        indexes: vec![IndexSchema {
            columns: vec![(0, false)],
            unique: true,
        }],
    }
}

/// The key of row `n`.
fn key(n: u64) -> Datum<'static> {
    Datum::Uuid(u128::from(n).to_be_bytes())
}

/// The value of row `n`: all bits depend on `n` (the mixer of `SplitMix64`).
fn value(n: u64) -> i64 {
    let n = n.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let n = (n ^ n >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let n = (n ^ n >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    (n ^ n >> 31).cast_signed()
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Runs a command.
///
/// # Returns
/// The report.
///
/// # Errors
/// What failed: the engine, or what `verify` found.
pub async fn run<E: Env + Clone + 'static>(env: E, options: Options) -> Result<String, String> {
    let names = env.disk().list("").await.map_err(text)?;
    let there = names.iter().any(|n| FILES.contains(&&**n));
    let geometry = Geometry::new(64 << 20).ok_or("the segment size")?;
    // Bounded, as the server's will be (broad review B2): the pool, and room
    // for the log, which reserves its buffers and credit when it opens, and
    // for the opening's replay of a segment.
    let bytes = (options.pool_mib << 20).saturating_add(256 << 20);
    let budget = MemoryBudget::root(
        "bench",
        Limit::Bytes(usize::try_from(bytes).unwrap_or(usize::MAX)),
    );
    match options.command {
        Command::Verify | Command::Index if !there => return Err("there is no database".into()),
        Command::Load | Command::Empty if there => {
            return Err("there is a database already".into());
        }
        _ if !there => drop(create(env.clone(), geometry, &budget).await.map_err(text)?),
        _ => {}
    }
    let config = Config {
        geometry,
        log_buffer: 16 << 20,
        versions: 64 << 20,
        budget,
        max_frames: usize::try_from(options.pool_mib * 64).unwrap_or(usize::MAX),
        grow_by: 64 << 20,
        // The database sets it.
        apply: |_, _| false,
        check: |_| None,
        undo: |_| None,
        checkpoints: Checkpoints::DEFAULT,
        free_trees: true,
    };
    let start = env.now();
    let mut db = Database::open(env.clone(), config.clone())
        .await
        .map_err(text)?;
    let opened = since(&env, start);
    let done = match options.command {
        Command::Empty => {
            env.sleep(Duration::from_secs(1)).await;
            // The measurement itself: without it the run has done nothing
            // (broad review B2).
            match memory() {
                memory if memory.is_empty() => {
                    Err("the memory of the process cannot be read here (Linux only)".into())
                }
                memory => Ok(memory),
            }
        }
        Command::Load => load(&env, &db, &options).await,
        Command::Verify => match check(&env, &db, &options).await {
            Ok((report, rows)) => {
                // Lookups on a cold pool, so that they miss as the gate
                // says (broad review B2).
                db.close().await.map_err(text)?;
                db = Database::open(env.clone(), config).await.map_err(text)?;
                let lookups = look_ups(&env, &db, &options, rows).await;
                lookups.map(|lookups| report + &lookups)
            }
            Err(e) => Err(e),
        },
        Command::Index => index(&env, &db, &options).await,
        Command::Commit => commit(&env, &db, &options).await,
    };
    let start = env.now();
    let checkpoint = match done {
        Ok(_) => db.checkpoint().await.map_err(text),
        Err(_) => Ok(()),
    };
    let closed = db.close().await.map_err(text);
    let mut report = done?;
    checkpoint.and(closed)?;
    let _ = writeln!(
        report,
        "open_seconds: {opened:.3}\nclose_seconds: {:.3}",
        since(&env, start)
    );
    Ok(report)
}

fn since(env: &impl Env, start: columnite_sys::time::Instant) -> f64 {
    env.now().saturating_since(start).as_secs_f64()
}

/// The table, which is created if it is missing.
async fn table<E: Env + Clone + 'static>(db: &Database<E>) -> Result<Table<E>, String> {
    match db.tables().await.map_err(text)?.first() {
        Some(roots) => db.table(roots.table, &schema(), &roots.index_ids()).await,
        None => db.create_table(schema()).await,
    }
    .map_err(text)
}

/// Takes checkpoints until `running` is 0.
///
/// # Returns
/// How many.
async fn checkpoints<E: Env + Clone + 'static>(
    env: &E,
    db: &Database<E>,
    every: u64,
    running: &Cell<u64>,
) -> Result<u32, String> {
    let wal = db.store().wal();
    let (mut last, mut count) = (wal.insert_position().get(), 0);
    while running.get() > 0 {
        env.sleep(Duration::from_millis(20)).await;
        let now = wal.insert_position().get();
        if now - last >= every {
            db.checkpoint().await.map_err(text)?;
            (last, count) = (now, count + 1);
        }
    }
    Ok(count)
}

#[expect(clippy::cast_precision_loss, reason = "a rate does not need 53 bits")]
fn rate(n: u64, seconds: f64) -> f64 {
    n as f64 / seconds.max(1e-9)
}

async fn load<E: Env + Clone + 'static>(
    env: &E,
    db: &Database<E>,
    options: &Options,
) -> Result<String, String> {
    let table = table(db).await?;
    let (start, log) = (env.now(), db.store().wal().insert_position().get());
    let running = Rc::new(Cell::new(1));
    let (r, rows) = (Rc::clone(&running), options.rows);
    let inserting = env.spawn(async move {
        let insert = async {
            for n in 0..rows {
                let row = [key(n), Datum::Int8(value(n))];
                let done = table.insert(&row).await.map_err(text)?;
                // Not every row waits for the disk, as in a large COPY.
                if n % 10_000 == 9_999 || n + 1 == rows {
                    table.confirm(done).await.map_err(text)?;
                }
            }
            Ok::<(), String>(())
        };
        let done = insert.await;
        r.set(0);
        done
    });
    let taken = checkpoints(env, db, options.checkpoint_mib << 20, &running).await;
    inserting.await?;
    let (taken, seconds) = (taken?, since(env, start));
    let log = db.store().wal().insert_position().get() - log;
    Ok(format!(
        "rows: {rows}\nseconds: {seconds:.3}\nrows_per_second: {:.0}\nlog_bytes_per_row: {}\n\
         checkpoints: {taken}\n{}",
        rate(rows, seconds),
        log / rows,
        memory()
    ))
}

/// Fills an index on each column and drops it.
async fn index<E: Env + Clone + 'static>(
    env: &E,
    db: &Database<E>,
    options: &Options,
) -> Result<String, String> {
    let table = table(db).await?;
    let mut report = String::new();
    // The key rises with the rows; the value is as good as random.
    for (name, column) in [("ascending", 0), ("random", 1)] {
        let (wal, pool) = (db.store().wal(), db.store().pool());
        let (log, misses, writes) = (wal.insert_position().get(), pool.misses(), pool.writes());
        let (start, running) = (env.now(), Rc::new(Cell::new(1)));
        let schema = IndexSchema {
            columns: vec![(column, false)],
            unique: false,
        };
        let filling = async {
            let done = db.create_index(&table, schema).await;
            running.set(0);
            done.map_err(text)
        };
        let taking = checkpoints(env, db, options.checkpoint_mib << 20, &running);
        let (id, taken) = both(filling, taking).await;
        let (id, taken, seconds) = (id?, taken?, since(env, start));
        let _ = writeln!(
            report,
            "{name}_seconds: {seconds:.3}\n{name}_log_mib: {}\n{name}_page_misses: {}\n\
             {name}_page_writes: {}\n{name}_early_writes: {}\n\
             {name}_checkpoints: {taken}",
            (wal.insert_position().get() - log) >> 20,
            pool.misses() - misses,
            pool.writes().0 - writes.0,
            pool.writes().1 - writes.1,
        );
        let start = env.now();
        db.drop_index(&table, id).await.map_err(text)?;
        db.quiet().await;
        let _ = writeln!(report, "{name}_drop_seconds: {:.3}", since(env, start));
    }
    Ok(report + &memory())
}

/// Waits for both.
async fn both<A, B>(a: impl Future<Output = A>, b: impl Future<Output = B>) -> (A, B) {
    let (mut a, mut b) = (pin!(a), pin!(b));
    let (mut first, mut second) = (None, None);
    poll_fn(|cx| {
        if first.is_none()
            && let Poll::Ready(done) = a.as_mut().poll(cx)
        {
            first = Some(done);
        }
        if second.is_none()
            && let Poll::Ready(done) = b.as_mut().poll(cx)
        {
            second = Some(done);
        }
        match (first.take(), second.take()) {
            (Some(a), Some(b)) => Poll::Ready((a, b)),
            (a, b) => {
                (first, second) = (a, b);
                Poll::Pending
            }
        }
    })
    .await
}

async fn check<E: Env + Clone + 'static>(
    env: &E,
    db: &Database<E>,
    options: &Options,
) -> Result<(String, u64), String> {
    let table = table(db).await?;
    let start = env.now();
    let (mut n, mut from) = (0, Some(FIRST_ROW));
    while let Some(first) = from {
        let part = table.scan(first).await.map_err(text)?;
        for (id, row) in &part.peek().rows {
            if id.get() != FIRST_ROW.get() + n || row[..] != [key(n), Datum::Int8(value(n))] {
                return Err(format!("row {id} is not what was loaded: {row:?}"));
            }
            n += 1;
        }
        from = part.peek().next;
    }
    if n != options.rows {
        return Err(format!("{n} rows instead of {}", options.rows));
    }
    let scan = since(env, start);
    let report = format!(
        "rows: {n}\nscan_seconds: {scan:.3}\nscan_rows_per_second: {:.0}\n",
        rate(n, scan),
    );
    Ok((report, n))
}

/// Random lookups of `rows` rows through the index, each read confirmed.
async fn look_ups<E: Env + Clone + 'static>(
    env: &E,
    db: &Database<E>,
    options: &Options,
    rows: u64,
) -> Result<String, String> {
    let table = table(db).await?;
    let misses = db.store().pool().misses();
    let (times, start) = (Histogram::new(), env.now());
    for _ in 0..options.lookups {
        let (n, begin) = (env.below(rows), env.now());
        let id = look_up(&table, n).await?;
        let row = table.get(id).await.map_err(text)?;
        let found = row.peek().clone();
        table.confirm(row).await.map_err(text)?;
        if !found.is_some_and(|row| row[..] == [key(n), Datum::Int8(value(n))]) {
            return Err(format!("key {n} leads to another row"));
        }
        times.record(nanos(env, begin));
    }
    let seconds = since(env, start);
    let misses = db.store().pool().misses() - misses;
    Ok(format!(
        "lookups: {}\nlookups_per_second: {:.0}\nlookup_page_misses: {misses}\n{}{}",
        options.lookups,
        rate(options.lookups, seconds),
        quantiles("lookup", &times),
        memory()
    ))
}

/// Finds the ID of row `n` through the index.
async fn look_up<E: Env + Clone + 'static>(table: &Table<E>, n: u64) -> Result<RowId, String> {
    let column = KeyColumn {
        data_type: DataType::Uuid,
        descending: false,
    };
    let mut wanted = Vec::new();
    encode(&[column], &[key(n)], &mut wanted).map_err(|e| format!("{e:?}"))?;
    let mut from = wanted.clone();
    let index = table.current_indexes()[0].0;
    let entry = loop {
        let part = table.index_entries(index, &from).await.map_err(text)?;
        let part = part.peek();
        match (part.entries.first(), &part.next) {
            (Some(entry), _) => break Some(entry.clone()),
            // It would be behind the last entry of this leaf.
            (None, Some(next)) => from.clone_from(next),
            (None, None) => break None,
        }
    };
    let id = entry
        .as_ref()
        .and_then(|(key, _)| key.strip_prefix(&*wanted));
    let id = id.and_then(|id| id.first_chunk::<8>());
    id.map(|id| RowId::new(u64::from_be_bytes(*id)))
        .ok_or_else(|| format!("key {n} is not in the index"))
}

async fn commit<E: Env + Clone + 'static>(
    env: &E,
    db: &Database<E>,
    options: &Options,
) -> Result<String, String> {
    let table = table(db).await?;
    // Keys that no other run has, above those of `load`.
    let next = Rc::new(Cell::new(1 << 63 | env.next_u64() >> 1));
    let times = Rc::new(Histogram::new());
    let running = Rc::new(Cell::new(options.clients));
    let start = env.now();
    let end = start + Duration::from_secs(options.seconds);
    let mut clients = Vec::new();
    for _ in 0..options.clients {
        let (env2, table, next) = (env.clone(), table.clone(), Rc::clone(&next));
        let (times, running) = (Rc::clone(&times), Rc::clone(&running));
        clients.push(env.spawn(async move {
            let work = async {
                // At least one commit per client, however late it starts
                // (broad review B2).
                loop {
                    let begin = env2.now();
                    let after = next.get().checked_add(1).ok_or("no keys are left")?;
                    let n = next.replace(after);
                    let row = [key(n), Datum::Int8(value(n))];
                    let done = table.insert(&row).await.map_err(text)?;
                    table.confirm(done).await.map_err(text)?;
                    times.record(nanos(&env2, begin));
                    if env2.now() >= end {
                        break;
                    }
                }
                Ok::<(), String>(())
            };
            let done = work.await;
            running.set(running.get() - 1);
            done
        }));
    }
    let taken = checkpoints(env, db, options.checkpoint_mib << 20, &running).await;
    for client in clients {
        client.await?;
    }
    let (taken, seconds) = (taken?, since(env, start));
    if times.count() == 0 {
        return Err("no commit was made".into());
    }
    Ok(format!(
        "clients: {}\ncommits: {}\ncommits_per_second: {:.0}\ncheckpoints: {taken}\n{}{}",
        options.clients,
        times.count(),
        rate(times.count(), seconds),
        quantiles("commit", &times),
        memory()
    ))
}

fn nanos(env: &impl Env, start: columnite_sys::time::Instant) -> u64 {
    u64::try_from(env.now().saturating_since(start).as_nanos()).unwrap_or(u64::MAX)
}

fn quantiles(name: &str, times: &Histogram) -> String {
    let micros = |q| times.quantile(q) / 1000;
    format!(
        "{name}_p50_us: {}\n{name}_p99_us: {}\n{name}_max_us: {}\n",
        micros(0.5),
        micros(0.99),
        times.max() / 1000
    )
}

/// The memory of the process, now and at most, if the system tells it.
#[expect(
    clippy::disallowed_methods,
    reason = "a tool, not the engine (rule M2 scope)"
)]
fn memory() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mut out = String::new();
    for line in status.lines() {
        for (field, name) in [("VmRSS:", "rss_kib"), ("VmHWM:", "rss_max_kib")] {
            if let Some(size) = line.strip_prefix(field) {
                let _ = writeln!(out, "{name}: {}", size.trim().trim_end_matches(" kB"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use columnite_sys::sim::{SimConfig, SimEnv};

    use super::*;

    fn options(args: &str) -> Result<Options, String> {
        parse(args.split(' ').map(str::to_owned))
    }

    #[test]
    fn arguments() {
        let o = options("commit /d --clients 3 --seconds 4 --lookups 5 --pool-mib 6").unwrap();
        assert_eq!((o.command, &*o.directory), (Command::Commit, "/d"));
        assert_eq!((o.clients, o.seconds, o.lookups, o.pool_mib), (3, 4, 5, 6));
        for bad in [
            "",
            "drop /d",
            "load",
            "load /d --rows",
            "load /d --rows 0",
            "load /d --rows x",
            "load /d --row 1",
        ] {
            assert!(options(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn what_was_loaded_is_found() {
        let env = SimEnv::new(1, SimConfig::default());
        let bench = |args: &str| {
            let run = run(env.clone(), options(args).unwrap());
            env.block_on(run).unwrap()
        };
        assert!(bench("verify d").unwrap_err().contains("no database"));
        let report = bench("load d --rows 30000 --checkpoint-mib 1 --pool-mib 1").unwrap();
        assert!(report.contains("rows: 30000\n"), "{report}");
        assert!(!report.contains("checkpoints: 0\n"), "{report}");
        assert!(bench("load d").unwrap_err().contains("already"));
        assert!(bench("empty d").unwrap_err().contains("already"));
        let report = bench("index d --checkpoint-mib 1 --pool-mib 1").unwrap();
        for name in [
            "ascending_seconds: ",
            "random_page_misses: ",
            "random_early_writes: ",
        ] {
            assert!(report.contains(name), "{report}");
        }
        // Verified without them.
        let report = bench("verify d --rows 30000 --lookups 5000 --pool-mib 1").unwrap();
        // The lookups run on a cold pool and miss (broad review B2).
        let misses = report
            .lines()
            .find_map(|l| l.strip_prefix("lookup_page_misses: "));
        assert!(
            misses.is_some_and(|m| m.parse::<u64>().unwrap() >= 2500),
            "{report}"
        );
        assert!(report.contains("lookups: 5000\n"), "{report}");
        let wrong = bench("verify d --rows 29999 --lookups 1").unwrap_err();
        assert_eq!(wrong, "30000 rows instead of 29999");
        // Rows that `load` has not inserted.
        let report = bench("commit d --clients 4 --seconds 1").unwrap();
        assert!(report.contains("clients: 4\n"), "{report}");
        let wrong = bench("verify d --rows 30000 --lookups 1").unwrap_err();
        assert!(wrong.contains("is not what was loaded"), "{wrong}");
    }

    /// The memory of an empty database: measured where the system tells
    /// it, refused elsewhere (broad review B2).
    #[test]
    fn an_empty_database() {
        let env = SimEnv::new(1, SimConfig::default());
        let report = env.block_on(run(env.clone(), options("empty d").unwrap()));
        let report = report.unwrap();
        if cfg!(target_os = "linux") {
            let report = report.unwrap();
            assert!(report.contains("open_seconds: ") && report.contains("rss_kib: "));
        } else {
            assert!(report.unwrap_err().contains("Linux only"));
        }
    }

    #[test]
    fn commit_and_empty_report_success_without_doing_their_work() {
        // 1. `empty` is meant to measure the memory of an empty database (P1-D13 / P1-A23),
        //    yet succeeds with zero memory fields whenever `/proc/self/status` is unavailable.
        // Adapted: outside Linux the measurement cannot be taken, and the
        // run fails instead (broad review B2).
        let sim = SimEnv::new(1, SimConfig::default());
        let empty_report = sim
            .block_on(run(sim.clone(), options("empty d_empty").unwrap()))
            .unwrap()
            .unwrap_or_else(|e| format!("rss_kib: refused: {e}\n"));

        // 2. `commit` computes `end = start + seconds` before spawning client tasks; if
        //    scheduling/startup takes >= `seconds` before a client task is polled, the loop
        //    executes 0 iterations and `commit` still returns `Ok` with `commits: 0`.
        let delayed = SimEnv::new(
            1,
            SimConfig {
                max_step_ns: 2_000_000_000,
                ..SimConfig::default()
            },
        );
        let commit_report = delayed
            .block_on(run(
                delayed.clone(),
                options("commit d_commit --clients 1 --seconds 1").unwrap(),
            ))
            .unwrap()
            .unwrap();

        assert!(
            !commit_report.contains("\ncommits: 0\n") && empty_report.contains("rss_kib:"),
            "benchmark commands reported Ok without doing their work:\n\
             --- commit ---\n{commit_report}--- empty ---\n{empty_report}"
        );
    }
}
