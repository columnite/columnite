# Catalog, format 1

The names and definitions of tables, columns and indexes. Decisions: P2-A9 in `docs/design/06-phase-2-decisions.md`. Code:
`columnite_catalog::rows`.

The catalog is two ordinary tables: their rows are on [pages of hot rows](hot.md), their indexes are [B+trees](btree.md) with
[keys](key.md), and their trees are in the [system root](system.md). Their definitions are not stored, they are below. The number of this
format is the version of the schema on the pages of the two tables. Format 1 is provisional until ALTER TABLE exists.

```mermaid
flowchart LR
    N["schema, name"] -->|index 1| R["sys.relations<br/>one row for each table and index"]
    R -->|table_id, index 2| R
    R -->|table_id, index 3| C["sys.columns<br/>one row for each column"]
    R -->|storage| S["system root<br/>trees"]
```

The first opening of a database makes tables 1 and 2 with indexes 1 to 3 in the same group of the log as the system root. They are never
dropped. An opening refuses a database without exactly these. The numbers in *Column* below are also the IDs of the columns on their pages.
The pages of all other tables have the schema version 1.

## `sys.relations`, table 1

| Column | Name | Type | Of a table | Of an index |
| --- | --- | --- | --- | --- |
| 1 | `table_id` | int4 | ID of the table | ID of its table |
| 2 | `id` | int4 | 0 | ID of the index |
| 3 | `storage` | int4 | ID of the table in the system root | ID of the index in the system root |
| 4 | `schema` | int4 | 2, `public` | that of its table |
| 5 | `name` | text | 1 to 63 bytes, no zero byte | the same |
| 6 | `version` | int4 | 1, and one more after each change of the definition | null |
| 7 | `is_unique` | bool | null | whether a key without nulls may be there only once |
| 8 | `is_primary` | bool | null | whether it is that of the primary key |
| 9 | `columns` | bytea | null | 3 bytes for each column of the key |

Columns 6 to 9 can be null, the others cannot. Unique indexes: 1 over (`schema`, `name`), 2 over (`table_id`, `id`), both ascending. They are
called `relations_name` and `relations_pkey`, the primary one.

A column of a key is its ID in the table (2 bytes, little-endian) and 1 for `DESC`, otherwise 0. There are 1 to 32 of them, in the
order of the key.

A table or an index gets its ID from its first storage: both numbers are the same at first. The ID never changes, `storage` can.

Schema 1 is `sys`, the catalog itself. No row has it: the two tables are not described in their own rows.

## `sys.columns`, table 2

| Column | Name | Type | Contents |
| --- | --- | --- | --- |
| 1 | `table_id` | int4 | ID of the table |
| 2 | `id` | int4 | ID of the column, 1 to 65,535, which is also on the pages of the table |
| 3 | `name` | text | 1 to 63 bytes, no zero byte; different for all columns of a table |
| 4 | `type` | int4 | the OID of the type, see below |
| 5 | `nullable` | bool | whether it can be null |
| 6 | `default` | text | null, or the text of an expression, at most 2,048 bytes |

Only column 6 can be null. Unique index 3 over (`table_id`, `id`), ascending, is called `columns_pkey` and is the primary one. The values of a row of the table are in the order of the IDs.

The types have the OIDs of PostgreSQL: bool 16, bytea 17, int8 20, int2 21, int4 23, text 25, float4 700, float8 701, date 1082,
timestamp 1114, timestamptz 1184, uuid 2950. There are no others.

## What belongs together

- Each table that is not *dropped* in the system root, except 1 and 2, is `storage` of exactly one row with `id` 0, and each of its indexes that
  is not *dropped* of exactly one other row with the same `table_id`.
- Each `table_id` has one row with `id` 0 and at least one column.
- All rows of a `table_id` in `sys.relations` have the same `schema`.
- Each column of a key is one of the table.
- A table has 1 to 256 columns, at most 16 indexes, and at most one primary index, which is unique and over columns that cannot be null.

While the log has a transaction without a commit, this holds only for what a snapshot sees. A row that cannot be read as above, or
rows that do not belong together, are damage (`XX001`). The limits, the rules for names and those of the primary index are
checked only when something is created; a reader need not check them.
