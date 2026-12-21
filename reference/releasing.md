# Releasing

Every bifrost crate shares one workspace version, so a release is one version
number covering every published crate.

## Procedure

1. Bump `[workspace.package] version` and every internal entry under
   `[workspace.dependencies]` in the root `Cargo.toml` to the new version.
2. In `CHANGELOG.md`, rename the `Unreleased` section to the new version and
   start a fresh empty `Unreleased` above it.
3. Run `brokkr check` and commit the bump on `main`.
4. Publish the crates to crates.io in dependency order (a crate is published
   only after everything it depends on). The straumr crates are path
   dependencies on a sibling checkout with a version beside the path, so the
   straumr versions the root `Cargo.toml` names must be on crates.io first.
5. Tag the commit that was published, annotated, as `v<version>`, and push the
   tag: `git tag -a v<version> -m "bifrost <version>"`, then
   `git push origin v<version>`.
6. Create the GitHub release from that tag:
   `gh release create v<version> --title "bifrost <version>" --notes "..."`,
   using that version's `CHANGELOG.md` section as the notes.

Steps 5 and 6 are not optional. A consumer pinning a reference checkout finds
the source of a published version by its tag; without one, the commit can only
be recovered from the `.cargo_vcs_info.json` inside the packaged crate.

The tag names the commit that was published, which is the commit recorded in
`.cargo_vcs_info.json`, not whatever `main` points at when the tag is made.
