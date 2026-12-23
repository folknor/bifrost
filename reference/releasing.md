# Releasing

Every bifrost crate shares one workspace version, so a release publishes all
15 crates under the same version number. Follow the procedure below for
every crates.io release.

## Procedure

Run these steps in order on `main`:

1. Bump `[workspace.package] version` and every internal crate entry under
   `[workspace.dependencies]` in the root `Cargo.toml` to the new version.
   Leaf crates (`bifrost-imap`, `bifrost-jmap`, `bifrost-google`,
   `bifrost-graph`, `bifrost-sync`) have no `[workspace.dependencies]` entry,
   and member dev-dependencies stay path-only so Cargo strips them on
   publish.
2. Update `#![doc(html_root_url = "https://docs.rs/bifrost-smtp/<version>")]`
   in `crates/smtp/src/lib.rs` to the new version.
3. In `CHANGELOG.md`, rename the `Unreleased` heading to the new version and
   add a fresh empty `Unreleased` section above it.
4. Run `brokkr check` and commit the version bump on `main`.
5. Publish the 15 crates to crates.io in dependency order, waiting for each
   layer to appear on the registry before publishing crates that depend on
   it:
   - Layer 1: `bifrost-types-macros`, `bifrost-sasl`
   - Layer 2: `bifrost-types`
   - Layer 3: `bifrost-mime`, `bifrost-net-core`
   - Layer 4: `bifrost-net`, `bifrost-smtp`, `bifrost-sync`
   - Layer 5: `bifrost-dav-core`, `bifrost-jmap`, `bifrost-google`,
     `bifrost-graph`
   - Layer 6: `bifrost-caldav`, `bifrost-carddav`
   - Layer 7: `bifrost-imap`
6. Create an annotated tag named `v<version>` on the exact commit that was
   published and push it:

   ```sh
   git tag -a v<version> -m "bifrost <version>"
   git push origin v<version>
   ```

7. Create the GitHub release from that tag, using the new version's section
   from `CHANGELOG.md` as the release notes:

   ```sh
   gh release create v<version> --title "bifrost <version>" --notes "..."
   ```

Steps 6 and 7 are not optional. A consumer pinning a reference checkout
finds the source of a published version by its tag; without one, the commit
can only be recovered from `.cargo_vcs_info.json` inside the packaged crate.

The tag must point to the commit that was published (the commit recorded in
`.cargo_vcs_info.json`), not whatever `main` happens to point to later.
