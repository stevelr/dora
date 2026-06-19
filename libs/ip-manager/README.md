# ip-manager

IP acquisition & allocation

### offline query data (`.sqlx/`)

Since sqlx 0.7, offline query metadata lives in a `.sqlx/` directory at the
workspace root (one file per query) instead of a single `sqlx-data.json`.
Regenerate it from the workspace root with a database available:

```
DATABASE_URL="sqlite://$PWD/em.db" cargo sqlx prepare --workspace
```

Check the resulting `.sqlx/` directory into version control. Offline builds
(e.g. CI, Docker) then work with `SQLX_OFFLINE=true` and no live database.
