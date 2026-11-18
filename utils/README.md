# Contributor tooling

Use Rust rather than adding Python scripts for new repository utilities. Put
each tool in `utils/<name>/` with its own `Cargo.toml` and `Cargo.lock`. Add a
nested `[workspace]` table; don't add it to Tau's workspace or depend on
workspace paths. Existing scripts don't need a bulk rewrite.

Package each utility in Nix with an explicit source fileset: include only its
manifest, lockfile, and the source and build inputs it needs. Expose
the release build in `flake.nix` and add that package to the dev shell. When a
derivation needs the command, add the same package to its `nativeBuildInputs`
and run the installed binary. Do not rebuild the utility with Cargo in either
caller. The release profile here is for standalone development tools; Tau
product code still uses non-release profiles in SelfCI.

The [Linked Specs installer](install-linked-specs-skills/) is an example. Its
package is defined in `nix/pkgs/install-linked-specs-skills.nix`. The shell hook
uses it to install the pinned skills, and `nix build .#linked-specs-skills-check`
uses the same installed command in a temporary Git checkout. Supply the skills
payload path separately at runtime; it is not an input to the Rust build.
