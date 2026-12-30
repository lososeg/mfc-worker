# Worker releases

Each build is versioned by backend, OS and architecture. The version in Cargo.toml is internal. The protocol has its own lifecycle. The last shared release [v0.6.0](https://github.com/lososeg/mfc-worker/releases/tag/v0.6.0) is the starting point for all eleven builds.

## 2026-12-30 · First independent releases

The following tags share a source commit. Each tag links to its own GitHub release with the original archive name, checksum and full release notes.

- [amd-linux-x64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/amd-linux-x64-v0.7.0)
- [amd-windows-x64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/amd-windows-x64-v0.7.0)
- [cpu-android-arm64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/cpu-android-arm64-v0.7.0)
- [cpu-linux-x64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/cpu-linux-x64-v0.7.0)
- [cpu-macos-arm64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/cpu-macos-arm64-v0.7.0)
- [cpu-macos-x64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/cpu-macos-x64-v0.7.0)
- [cpu-windows-x64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/cpu-windows-x64-v0.7.0)
- [metal-macos-arm64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/metal-macos-arm64-v0.7.0)
- [metal-macos-x64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/metal-macos-x64-v0.7.0)
- [nvidia-linux-x64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/nvidia-linux-x64-v0.7.0)
- [nvidia-windows-x64-v0.7.0](https://github.com/lososeg/mfc-worker/releases/tag/nvidia-windows-x64-v0.7.0)

CPU workers gain runtime SHA-256 selection. GPU workers precompute the first eight rounds per job. All workers support batch and load controls and preserve pending block solutions during share difficulty changes. Windows CPU and AMD workers also support temperature limits. The pool protocol is unchanged.

## Publish one or more builds

1. Check the last published release for **each** affected build. Choose a higher `MAJOR.MINOR.PATCH`. Increment patch for compatible fixes and performance, minor for new features and major for breaking changes. Before 1.0, increment minor for breaking changes and document the incompatibility. Reset lower components to zero. Moving to 1.0 needs a separate stability decision.
2. Update this log. Commit the sources on `master`. For each build, create an annotated tag at that same commit. Write English notes describing changes since its previous release, CLI defaults and compatibility. Keep local tag messages outside tracked files.
3. Push the branch and **only the selected tags** atomically. The workflow reads the annotations at the new branch tip. A branch push without worker tags or a pull request runs checks and creates development artifacts for all builds without publishing.
4. Verify each public release has the expected ZIP, SHA-256 file and source commit before updating any download catalog. Keep the previous verified links for builds that failed.

Example for an AMD Windows-only patch from the next commit, with the notes file prepared separately.

```sh
git tag -a amd-windows-x64-v0.7.1 -F amd-windows-notes.md
git push --atomic origin master refs/tags/amd-windows-x64-v0.7.1
```

For a group release, include each selected tag in the same push. Versions may differ. To publish tags added to an existing `master` tip, push the tags and run **Build worker release archives** manually on `master` with their space-separated names in the `tags` field. The same field supports retrying unpublished builds only. An empty manual selection runs development checks. The workflow verifies the tag, notes, target, executable version, archive contents and checksum. Published releases are immutable. Correct mistakes with a higher version.

If macOS runners are unavailable, select `macos-15-intel` for a manual retry. The workflow runs native tests on the matching architecture and checks the other architecture by cross-compilation. After changes limited to this guide and the release workflow, set `retry_commit` to the full original commit SHA to rebuild the missing tags from their exact sources. The workflow checks ancestry and refuses source changes. Leave published tags untouched.
