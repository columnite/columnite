# Review brief: manifest format

The brief for the S4 reviews of the second pull request of step 4 of Phase 1 (ADR 0015 item 2).
Reviewers get the [prompt](s4-review-prompt.md) with this brief and one lens below. Reading and
updating the two files, and creating a database, are the next pull request and get their own brief.

## Scope

- Specification: `docs/format/manifest.md`.
- Code: `crates/storage/src/manifest.rs`, `Anchor::is_possible` and `LogScanner::new` in
  `crates/wal/src/scan.rs`, `dump-manifest` in `tools/columnitectl/src/manifest.rs` and
  `tools/columnitectl/src/lib.rs`, `testing/fuzz/fuzz_targets/manifest.rs`.
- Documents you may read: P1-A18 in `docs/design/05-phase-1-decisions.md` (the author's claims),
  `docs/format/README.md`, `docs/format/wal.md`, `docs/format/page.md`.

A database whose manifest cannot be used cannot be opened. Two kinds of mistake are equally bad:
accepting a copy that names the wrong place in the log, and refusing a copy that a crash can leave,
because the other copy would have been good.

## Questions

1. Does the code write and read every field at exactly the offset, size and byte order the
   specification gives, and is every byte specified?
2. Can any input make `Manifest::decode`, `dump_manifest` or the texts of `CopyError` panic or
   overflow? Is there a limit to what `dump-manifest` reads?
3. Can a torn, lost, misdirected or partly completed write, starting from any two copies that the
   rules of P1-A18 allow, leave a copy that is classified as *refused*, or as valid with contents that
   were never written as a whole?
4. Is every copy that no crash leaves and this version cannot use *refused*, never merely unusable? Can
   an older release ever fall back to the other copy and overwrite a newer release's manifest?
5. Are the frozen bytes enough for that, whatever else a later format changes, including the length
   of the file?
6. Does `Anchor::is_possible` accept every anchor that a checkpoint or a creation can leave, and
   nothing that makes the log's reader panic or read the wrong place? Did taking it out of
   `LogScanner::new` change what the scanner accepts, other than positions in segments that
   cannot exist?
7. The contents alone decide which copy is used, never the name of its file. Is that so in the
   specification, the code and `dump-manifest`, and is it safe after a misdirected write or when
   somebody copied, renamed or swapped the files?
8. Are the SQLSTATEs and hints right for each failure?
9. Is the specification enough to write an independent reader and writer, and does its test vector
   follow from it? Does it contradict P1-A18, `wal.md` or `page.md`?
10. Does the format hold everything that opening needs (P1-A18), and is there anything in it that a
    later phase would have to change soon and could be settled now?

**Blocking:** a "no" to 1, 5, 6, 7 or 9; a "yes" to the first question of 2 or to 3; a "no" to the
first or a "yes" to the second question of 4.

## How to try to break it

- Tests go in the `tests` modules of the files in scope.
- Commands: `cargo test -p columnite-storage -p columnite-wal -p columnitectl`; Linux:
  `sh docker/test.sh cargo nextest run -p columnite-storage -p columnitectl`. The fuzz target needs
  nightly: `cd testing/fuzz && cargo +nightly fuzz run --fuzz-dir . manifest`.
- Ideas: your own encoder and decoder, written from the specification alone, in another language;
  every mixture of 512-byte pieces of two or three consecutive copies; copies whose fields sit at the
  limits; anchors close to a segment's end and to the largest LSN.

## Lenses

**Lens A, damage and crashes.** What a crash, a torn, lost or misdirected write, bit rot or a foreign
file leaves, and whether each case falls into the right one of the three results.

**Lens B, specification and compatibility.** Whether the specification alone is enough to write an
independent reader and writer; agreement between specification, code and design; what older and newer
releases do with each other's files; robustness against hostile files.
