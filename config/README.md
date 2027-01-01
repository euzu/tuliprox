Sample configuration.

`stalker_aliases.csv` is an example for a `stalker_batch` input. Its portal URLs deliberately retain the full Stalker
path, while authentication mode, MAC address, MAG preset, and endpoint preference can vary per alias.

## Login user credentials

The `user.txt` file uses the format `username:argon2_hash[:group1,group2,...]` (no groups defaults to `admin`).
`config/user.txt` ships with comments only and no default accounts. Generate password hashes locally with
`tuliprox --genpwd`.

## RBAC groups

The optional `groups.txt` file defines permission groups in `group_name:permission1,permission2,...` format.
See the [Config Reference](docs/src/configuration/config.md) for the full permission list and file format.
