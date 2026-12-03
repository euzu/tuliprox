# Upstream

Matchday is a port of Teamarr. This file records the Teamarr revision the port is based on, so later upstream
changes can be reviewed with `git diff <commit>..<new>` in a Teamarr checkout and carried over.

| Field | Value |
| --- | --- |
| Repository | <https://github.com/Pharaoh-Labs/teamarr> |
| Version | v2.27.0 |
| Commit | `5bf63b47edcffe0d0b9fa7cafffbacbac23ce59d` |
| Commit date | 2026-11-24 |

## Updating

1. In a Teamarr checkout: `git fetch && git diff 5bf63b47edcffe0d0b9fa7cafffbacbac23ce59d..<new> -- teamarr/ tests/`.
2. Port the relevant changes into the matching Rust modules (see the port map in `README.md`).
3. Update the commit and version in this file.
