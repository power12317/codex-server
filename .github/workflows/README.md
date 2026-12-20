# Codex Server CI

The fork ships the Linux app-server. Changes to the service, runtime deployment
or its check workflow run the focused service checks on pull requests into
`main` or `codex/native-model-runtime`. They are also available on demand.
The checks use the repository Rust toolchain, exercise release preparation,
formatting, worker integration and API request handling. Cargo dependency
policy runs separately for manifest, lockfile and policy changes.

The image workflows build and verify the actual Linux amd64 and arm64
artifacts on branch pushes. Changes confined to GitHub automation do not
rebuild images. Release tags and manual image dispatch retain their own
triggers. Only the fork image jobs can publish packages.

- Main publishes `ghcr.io/power12317/codex-server`.
- Native publishes `ghcr.io/power12317/codex-server-native-runtime`.

The upstream CLI installer, SDK distribution, TUI packaging,
Bazel workspace and full cross-platform V8 matrices are outside this service
pipeline. See the [deployment guide](../../deploy/cpa-runtime/README.md).
