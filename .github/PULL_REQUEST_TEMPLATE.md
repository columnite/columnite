<!--
The title becomes the commit subject on `main` (squash merge): English, imperative,
for example "Add WAL segment header". This description becomes the commit body.
-->

## What and why

## Checklist

- [ ] `cargo xtask ci` passes (and `cargo xtask docker-test` if `columnite-sys` changed).
- [ ] New behaviour has tests; a bug fix starts with a test that fails without it.
- [ ] Public items have rustdoc; documentation and diagrams (Mermaid) are updated.
- [ ] A hard-to-reverse decision (format, durability, `unsafe`, security, performance
      trade-off) has an ADR with its design review, or this is not such a change.
- [ ] New or changed `unsafe` code is listed below for its S4 review, or there is none.
- [ ] AI tools used for this change are named below, or none were used.

## Notes for the reviewer

<!-- AI tools used, `unsafe` changes, follow-ups, anything left out on purpose. -->
