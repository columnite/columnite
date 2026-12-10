# Gem exception

Additional permission under section 7 of the GNU Affero General Public License, version 3
("AGPL"), granted by the copyright holders of Kars.

**Gems.** A *gem* is a program that interacts with Kars only through the gem interface: the
types, functions and data formats defined by the `kars-gem-api` crate (licensed under
Apache-2.0) and documented in `docs/`, loaded by Kars as a WebAssembly module or as a native
plugin through that interface.

**Permission.** A gem is not considered a work based on Kars, a modified version of Kars, or
part of a combined work with Kars for the purposes of the AGPL, solely because Kars loads it,
runs it, or exchanges data with it through the gem interface. You may distribute and convey
such a gem under terms of your choice.

**Limits.** This permission does not cover:

- code that uses Kars internals other than the gem interface, including any crate of the
  Kars server besides `kars-gem-api`;
- modified versions of Kars itself, which remain under the AGPL;
- the official gems in `gems/`, which are licensed under the AGPL.

If you modify Kars, you may extend this permission to your version, but you are not
obligated to do so. If you do not wish to, delete this permission from your version.
