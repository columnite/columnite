# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub: open the repository's **Security**
tab and choose **Report a vulnerability**. If that is not possible, email
`security@columnite.com`. Do not open a public issue, pull request or discussion for a
security problem.

Include what you can: affected version or commit, the component (protocol decoder,
authentication, gem sandbox, storage, ...), steps to reproduce, and the impact you see.

## What happens next

- We confirm receipt within 7 days.
- We investigate, fix, and agree a disclosure date with you. Details are not disclosed
  before a fixed release is available (rule S7).
- We credit you in the advisory unless you prefer otherwise.

## Supported versions

Columnite has no release yet. Until 1.0, only the latest commit on the default branch receives
security fixes.

## Hardening in place

- `unsafe` code is confined to the crates listed in rule C1 and every block carries a
  `SAFETY` comment, enforced by clippy.
- The `io_uring` ring is created disabled, restricted to the opcodes Columnite uses, then enabled.
- Container tests run under Docker's default seccomp profile plus the three `io_uring`
  system calls (`docker/seccomp-columnite.json`), never unconfined.
- Dependencies are few, each needs an ADR, and `cargo deny` checks licenses, advisories and
  bans.
