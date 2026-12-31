### Fixed

- **The Windows release build no longer needs `unzip` to fetch liblbug (#1083).** GitHub's Windows
  runner stopped shipping `unzip` in Git Bash, which failed the release at the liblbug prefetch.
  The fetch script now falls back to Windows' built-in `tar.exe`. No change to the released
  binaries, or to macOS and Linux builds.
