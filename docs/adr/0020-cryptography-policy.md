# ADR 0020: Cryptography policy

- **Status:** Accepted
- **Date:** 2026-12-12
- **Source:** maintainer question: which cryptography can Columnite rely on, given quantum
  computers and recent attacks found by AI, if it is to serve blockchain (web3) uses later?

## Context

Columnite has no cryptographic code. The design plans TLS and SCRAM (Phase 2), stored credentials
for object storage (Phase 5), encryption at rest (Phase 7) and signed native gems (Phase 9). This
ADR sets the rules they must follow. It adds no code and no dependency; each dependency still
needs its own ADR (rule C7). It protects against: someone who reads or changes network traffic,
records it to decrypt later, steals a disk or a backup, alters one (detected once encryption at
rest is on, except that old valid data is put back, which Phase 7 must address), or offers a
forged gem. Someone who
controls the running server is out of scope.

State of the field, checked on 2026-12-12:

| Fact | Consequence |
| --- | --- |
| NIST deprecates RSA, ECDSA, EdDSA and (EC)DH after 2030 and disallows them after 2035 ([IR 8547](https://csrc.nist.gov/pubs/ir/8547/final), October 2026) | Nothing that must stay safe for years may rest on them alone |
| Breaking a 256-bit elliptic curve may take [under 500,000 physical qubits and minutes](https://research.google/blog/safeguarding-cryptocurrency-by-disclosing-quantum-vulnerabilities-responsibly/) (Google, March 2026). No such machine exists. Google migrates [by 2029](https://blog.google/innovation-and-ai/technology/safety-security/cryptography-migration-timeline/) | Data recorded today can be decrypted later; signatures are at risk once a machine exists |
| An AI-found quantum algorithm solves some structured-lattice problems in quasi-polynomial time ([papers](https://github.com/anthropics/formal-math/tree/main/lattices), November 2026, not peer-reviewed as far as we found). By its authors' account it is not practical for ML-KEM and ML-DSA. [CIRG](https://cirg.org/statements/1/), an independent group, advises to continue the migration, use the highest level an application can support, combine different foundations, and stay able to change; it expects improvements | Usable, but not alone |
| AES: an AI-found attack improves on earlier ones for [7 of the 10 rounds of AES-128](https://www.anthropic.com/research/discovering-cryptographic-weaknesses). NIST rates AES-256 in its highest category | AES-256, not AES-128, for stored data |
| ML-KEM (FIPS 203), ML-DSA (204) and SLH-DSA (205) are final. Falcon and HQC are [not](https://csrc.nist.gov/projects/post-quantum-cryptography) | Only final standards protect Columnite itself |
| Blockchains diverge: Ethereum plans [hash-based signatures](https://ethereum.org/roadmap/security/quantum-resistance/), Solana is reported to have [chosen Falcon](https://cointelegraph.com/news/solana-introduces-post-quantum-solution-falcon-on-two-validator-clients), Bitcoin's [BIP-360](https://bips.dev/360/) is a draft without a new signature | No chain's scheme belongs in the core |

Not verified: NSA's CNSA 2.0 requirements, and any NIST reaction to the November result.

## Decision

### Rules

1. **No home-made cryptography.** Primitives and protocols come from maintained libraries. SigV4
   request signing (an HMAC over a text) is the one protocol written by hand, on a library's HMAC.
2. **Few places.** TLS is rustls at the network edge. Everything else goes through one crate, at
   layer 0 so that `columnite-sys` can use it, created with its first user. It offers tasks (seal,
   open, verify), not algorithms, and receives its randomness from the caller.
3. **Every stored key, ciphertext, signature and digest has an authenticated suite**: one number
   for the algorithms and their parameters, from a fixed list. A digest's suite is authenticated
   by the object that contains it. Small objects name a key instead,
   and the key belongs to exactly one suite. Standard formats that name their algorithm (SCRAM
   verifiers, certificates) are exempt.
   - The verifier takes the permitted suites from the trusted key and the purpose, never from the
     object alone. An unknown suite is refused.
   - Configuration can remove suites, not add them. A retired suite is readable for migration
     only. One that no longer proves authenticity is refused at once, except by an explicit
     offline recovery command.
4. **Randomness** for keys, nonces, salts, cancel keys and tokens comes from the operating system,
   through an interface of its own in `columnite-sys`, not from the trait `Rng`, whose generator
   is predictable. The simulator implements it from its seed; the server binary must have no way
   to construct that one. How TLS runs in the simulator is decided with Phase 2.
5. **Root keys come from outside the data directory** and never appear in it, nor in backups, the
   WAL, logs, dumps or `sys`. Without one, the server refuses to store secrets. This is needed in
   Phase 5, for object-storage credentials, not only in Phase 7.
6. **Review.** Cryptographic code, and code that parses its inputs, falls under rule S4. It is
   tested with the standards' official vectors.

### Choices

| Purpose | Choice |
| --- | --- |
| Connections | TLS 1.3 only, in both directions, without 0-RTT. **Connections that are not local require it; plaintext needs an explicit setting** and is visible in `sys`. Against an attacker who *changes* traffic this holds only for clients that verify the certificate and host name (`verify-full`) or require channel binding, so documentation and examples use `verify-full` |
| Key exchange | X25519MLKEM768 is preferred: a client that supports it but sent only a classical share is asked for it. Clients without it fall back to X25519 or P-256, which is visible in `sys` and can be refused by a setting. Between Columnite servers there is no fallback |
| Certificates | Whatever the peer's authority issues, including RSA and ECDSA, because public authorities issue nothing else yet. A recorded handshake gains nothing from breaking them later; a server whose certificate is still trusted by then can be impersonated |
| Passwords | SCRAM-SHA-256; never `md5` or `password`. Channel binding is offered, and a setting requires it, because some drivers lack it |
| Stored data | AES-256 in an authenticated mode; its keys are wrapped by a symmetric key |
| Digest, MAC, key derivation | SHA-256, HMAC, HKDF |
| Signatures and public-key encryption in anything stored | Two schemes on unrelated foundations, both required |

**Never used** to protect anything: MD5, SHA-1, RC4, DES, 3DES, ECB, unauthenticated encryption,
RSA encryption or key exchange, TLS 1.2 and older; nor, in anything stored, an elliptic curve or a
structured lattice alone. CRC32C detects accidents only.

### Decided now: 64 bytes at the end of every page

Encrypting a page in place needs room for a nonce, a tag and a key ID, about 44 bytes. The page
header is full, and a full page cannot be shrunk: a mapping page as designed (P1-D3) has 32 bytes
left. So **bytes 16,320 to 16,384 of every page are reserved**: zero, checked, covered by the
checksum. The mapping fan-out becomes 1,018 instead of 1,020.

- Cost: 0.4% of the space. Gain: one page layout, encrypted or not, and encryption can be turned
  on and keys can be rotated by rewriting pages. It follows the policy of the
  [Phase 1 decisions](../design/05-phase-1-decisions.md): a reserved field is cheaper than a
  migration.
- The change to `page.md` and its code is a pull request of its own, with S4 reviews, before the
  buffer manager (step 5). The WAL needs no reserve: a new format starts at a new segment.

### Decided later, with constraints

- **Phase 7, encryption at rest,** also covers the WAL, cold blocks, the manifest, spill files and
  backups. Constraints: *an LSN alone is not a nonce*, since after a crash, or in a copy of the
  database, the same LSN is written again with other contents, and a repeated AES-GCM nonce
  reveals data and allows forgeries. The authentication covers the cluster ID and the position.
  Checksums are of ciphertext. Whether a page must be encrypted comes from authenticated state
  outside the page, never from its reserve or header: otherwise a plaintext page could be put in
  its place. Once a conversion is complete, plaintext pages are refused. Turning encryption on
  raises the file format, so that older releases refuse the file. Plaintext in old WAL, backups
  and discarded blocks is not erased by it. The design must say what it does about old but valid pages being
  put back.
- **Phase 9, native gems:** schemes (candidates Ed25519 with SLH-DSA, which does not rest on
  lattices; we found no published audit of a Rust SLH-DSA), trust root, revocation, rollback.
  Until then native gems are not loaded.
- **Blockchain gems** are not in the plan yet. Reading today's chains takes elliptic curves
  (secp256k1, Ed25519, BLS12-381), so:
  - Columnite's own security never depends on a chain gem or on the libraries it brings. Such gems
    are the one exception to rule 2, and to the list above, and only to *verify* chain data.
  - They hold no private keys and do not sign, unless an ADR allows it.
  - Signatures and keys are variable-length bytes with a scheme identifier, not fixed-size types:
    an Ethereum signature of 65 bytes is 5,646 in [EIP-8141](https://eips.ethereum.org/EIPS/eip-8141)
    (a draft). That takes the values above 2 KiB planned for Phase 2; such values cannot be
    indexed directly, their digest can.

This policy is reviewed at the start of each phase that adds cryptography.

## Options considered

- **Elliptic curves only, migrate later.** Rejected: recorded traffic and stolen backups cannot be
  migrated.
- **Post-quantum algorithms only.** Rejected: the November result, and their young
  implementations; a hybrid is as strong as its better half.
- **Refuse clients without hybrid key exchange.** Rejected as the default: many drivers lack it.
- **No page reserve, encryption chosen at creation** (proposed by `egm-design`): no space lost, but
  two page layouts to test, and an export and restore to turn encryption on.

## Consequences

- A broken algorithm costs a new suite and a rewrite of the affected data, not a new design. Copies
  that were already stolen stay readable with the old one.
- Clients without TLS 1.3 cannot connect over a network by default.
- Some connections remain open to a future quantum computer; they can be listed and refused.
- Not decided here: libraries, the encryption mode, key rotation, FIPS 140 validation.

## EGM review

The first draft was read by four reviewers on 2026-12-12; all asked for changes.

| Reviewer | Main findings | Handling |
| --- | --- | --- |
| `egm-design` | No rule against plaintext connections; a broken signature suite stayed accepted; simulated randomness versus release builds; gem rules contradicted the rest; the page-space argument was wrong | All taken. On page space its other solution is listed under options; it called the reserve the better one when it read the second version, where it found three gaps (plaintext pages during conversion, clients that do not verify, altered storage), now closed |
| `egm-inventive-catalyst` | Reserve 64 bytes per page now; key IDs instead of suite numbers; configuration may only remove suites; the crate must lie below `columnite-sys` | Taken. Its WAL key per opening is left for Phase 7 |
| `egm-zoom-out` | Half of the draft was premature; key custody was missing; gem schemes belong to Phase 9 | Taken; the blockchain rules are kept, shortened, because the maintainer asked for them |
| `egm-codebase-details` | Conflicts with the architecture document, rule S4 and `SECURITY.md`; credentials arrive in Phase 5 | Documents amended in the same change; the statement on `SECURITY.md` removed |
