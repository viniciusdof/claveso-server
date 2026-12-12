# Operations

## Where the data lives

Everything the server owns is under `storage.data_dir` (`/data` in the container):

- `claveso.db` plus `claveso.db-wal` and `claveso.db-shm`: the database.
- `secret.key`: the key that encrypts connector credentials, generated on first boot with mode
  `0600` unless `CLAVESO_SECRET_KEY` is set.
- `server.lock`: held while a server is running.
- `backups/`: database backups.
- `cache/`: cover thumbnails and transcodes. Disposable; both rebuild themselves.

## Backups

The database is the only state worth backing up. Music files are yours, and the caches rebuild.

**Automatic.** Settings → Backups writes one backup every `interval_hours` (24 by default) and
keeps the newest `keep` (7 by default). Set the interval to `0` to turn
scheduled backups off. The maintenance step runs every hour and only writes a backup when the
newest one is older than the interval.

**Manual.** Settings → Backups → "Back up now", or from the command line:

```sh
claveso-server backup                      # into <data_dir>/backups
claveso-server backup --out /media/usb/claveso.db
claveso-server backup list                 # newest first
```

Backups are written with `VACUUM INTO`, so they are consistent snapshots taken while the server
keeps serving. They are named `claveso-YYYYMMDD-HHMMSS-mmm.db` in UTC, with milliseconds so two
backups in the same second still get their own file. Move them off the machine yourself: nothing deletes files outside the
backups directory, and pruning only ever removes `claveso-*.db` there.

**Back up `secret.key` once, separately.** It is not in the database backup. Without it, connector
accounts come back marked `needs_relink` after a restore (the key can be re-created, but the
stored credentials become unreadable). If you use `CLAVESO_SECRET_KEY`, keep that value instead.

## Restore

Stop the server first and run the command with the same configuration as the server (the same
`data_dir`). `restore` takes the lock, so it refuses to run while a server holds it, and nothing
else may write to the database while it runs.

```sh
docker stop <container>
docker run --rm -v <data-volume>:/data <image> restore /data/backups/claveso-20260101-120000.db
docker start <container>
```

`restore` verifies `PRAGMA integrity_check` and that the backup's migration checksums match this
binary, copies the current database into the backups directory, and then replaces it. Pass
`--yes` to skip the confirmation prompt. Migrations for the restored schema run at the next boot;
a backup from another version is refused rather than half-applied.

## Password recovery

```sh
docker exec -it <container> claveso-server user reset-password admin
docker exec -it <container> claveso-server user create alice --admin
```

`user reset-password` signs that user out on every device and browser. Both commands open the
database directly and work while the server runs (SQLite WAL). Passwords are prompted without
echo, or read from stdin with `--password-stdin` (one trailing newline is stripped) for scripts.
The minimum length is the `auth.min_password_chars` setting.

The full command-line reference is [cli.md](cli.md).
