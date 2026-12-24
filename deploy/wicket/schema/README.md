# wicket's zonespec/v1, vendored

`zonespec-v1.schema.json` and `zonespec.md` are copied verbatim from wicket's
`docs/reference/` at wicket commit f7bb46f4 (main, 2026-12-24: adds delegate_inject). CI validates the `zone` of every
`deploy/wicket/*.yaml` against the schema (mf-p2p). When wicket's schema changes, copy both files
again and update the commit above.
