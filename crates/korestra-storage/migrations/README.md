Korestra's schema. `V1__baseline.sql` builds it in one step; a later change is a new
file, `V{n}__{description}.sql` (no leading zeros, contiguous from 1), never an edit of
an applied one. Each file runs in one transaction and is recorded in `korestra_schema`
with its checksum. The rules are checked by `korestra_storage::audit_migrations_dir`.
