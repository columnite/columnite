# testing/sqltest

SQL correctness tests: a [sqllogictest](https://www.sqlite.org/sqllogictest/) runner and a
differential runner that compares Columnite results with PostgreSQL and DuckDB used as oracles
(decision K4).

**Status:** empty until there is SQL to test. The runner arrives with the first SQL surface in
Phase 2 (see [the phase plan](../../docs/design/03-phase-plan.md)); its format and oracle rules
are decided then, through an ADR.
