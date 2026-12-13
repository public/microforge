# The backup bucket's lifecycle rule

B2 doesn't delete a file on an S3 DELETE: it hides it, and the hidden version is stored (and billed)
until a lifecycle rule removes it. Until 2026-12-13 public-microforge had no rule, so every backup
tarball and LFS object mf deleted was still there.

The rule (set 2026-12-13, Alex): hidden versions go 1 day after they're hidden; multipart uploads
left unfinished go after 7 days. `b2-lifecycle.yaml` is a one-off wicket program that reads the
rules and sets them, with mf's backup key from the vault (the key never leaves the box). It reaches
B2's S3 host spliced, as mf's own box does: wicket strips a box's own Authorization header from a
host it inspects, and the program signs its requests (SigV4) itself.

    sg wicket-operators -c "wicket run deploy/wicket/b2-lifecycle/b2-lifecycle.yaml"

Object Lock (mf-9e8.5) would keep locked versions however the rule reads; set its period to what
the backups must survive.
