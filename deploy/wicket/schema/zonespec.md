# zonespec/v1

`zonespec/v1` is the published schema of a zone: the `zone` section of a [manifest](manifest.md#zone),
and the zone the `spawn` tool takes. It is a JSON Schema (draft 2020-12) in
[`zonespec-v1.schema.json`](zonespec-v1.schema.json), with `$id`
`https://github.com/public/wicket/zonespec/v1` (an identifier, not a download location). In the
code its name is `wicket_core::ZONESPEC_SCHEMA` ([#888](https://github.com/public/wicket/issues/888)).

## What it covers

The schema is generated from the Rust type, `wicket_core::ZoneSpec`, and every type in it, so it
says what wicket's own parser does:

- every object refuses a field it doesn't name (`additionalProperties: false`, as the types'
  `deny_unknown_fields`);
- a field with a default is optional, and its default is in the schema;
- the lists that may be left empty in YAML (`reach:` with nothing after it) take `null` as well;
- enums list their spellings exactly (`gvisor`, `keep_newest`);
- `splice` (whether the egress proxy splices through the hosts a zone allows wholesale) is `"on"` or
  `"off"`, and also a boolean, as wicket reads it: `true` is `on`, `false` is `off` (YAML 1.1 reads
  a bare `off` as `false`). Any other value is refused. It defaults to `on`, and wicket writes it
  only when it is `off`;
- durations (`limits.timeout`, `limits.authority`, `limits.exit_grace`, a volume's `retention`),
  sizes (`limits.memory`, `limits.output`) and reach and forbid hosts have a `pattern`.

A YAML manifest's `zone` is the same data, read as JSON, with one difference: wicket's YAML reader
also takes a plain scalar of another type where a string or a number is due (`name: 30`,
`cpus: "2"`), and the schema doesn't. Every zone in `examples/` validates.

What the schema leaves to wicket: checks across fields or values (a reach rule names at least one
method and path, an inject `format` has `{secret}`, every limit is a positive bound, a valid image
reference, `wildcards.max_names` at least 1, exactly one of a warm directory's `key` and
`key_prefix`, and a `key_prefix` ending in `/` with normal segments), and the rarer spellings the
parsers take. A pattern is
narrower than its parser, apart from a number's size and a duration's precision (`1.5ns`): a value
it accepts, wicket reads. A zone that validates can still be refused when it loads, with a message
that says why.

wicket-core's tests keep the file equal to the types: one fails when the generated schema differs
from the committed file, others check the schema against serde field by field and validate every
zone under `examples/` against it. After a change to `ZoneSpec`, regenerate the file with
`WICKET_UPDATE_FIXTURES=1 cargo test -p wicket-core --lib zonespec`, and check the diff against the
rule below.

## Compatibility

Since every object refuses an unknown field, a v1 reader refuses a zone with a field it doesn't
know: it fails narrow. The same holds for a value: a v1 reader refuses an enum value or a spelling
it doesn't know. So one test decides every change, for a field, an enum value or a spelling alike:
is it safe for an old reader to refuse a zone that uses it?

- a new field, a new enum value, or a spelling a deserializer starts to accept (`splice: off`
  also as `false`) may be added to v1 if it only narrows (a zone that uses it may do less, never
  more), so that an old reader refusing it is safe;
- anything else is `zonespec/v2`: one that widens, a new meaning for a field or a value, a removed
  or renamed field, value or spelling, a default that changes.

`splice`'s boolean spelling arrived before v1 was published, so it is simply part of v1.

`own` (wk-avss5) is a v1 field by that test: it only narrows (the box itself does less than its
zone, which stays what it may lend its children), so a reader that refuses it is safe. Whether an
`own` is within its zone is one of the checks across fields the schema leaves to wicket.

`tcp` (wk-6ynry.1) gives a zone a path out, and is v1 for the reason every addition is safe to
refuse: a reader that doesn't know it refuses the whole zone, so it never runs a zone without the
rule's limits, and never runs it wider. Its meaning (one host, one port, nothing else) can only
narrow in later versions.

`delegate_inject` (wk-onc50.12) is v1 by the same test as `tcp`: a reader that doesn't know it
refuses the whole zone, so it never runs a zone without its limits. It lets a zone's children take
credentials the zone holds for them; the zone never applies them itself, and a node is never sent
them (wicket strips the field from what a node gets).

`llm.max_requests` and `llm.max_output_tokens` are optional in v1, with no default (wk-lz0mk):
leaving either unset means uncapped. Earlier v1 builds defaulted them to `300` and `400000`; a
manifest that relied on those defaults must now state its caps explicitly. The v1 schema fixture
records the fields as optional with no default, and a zone that leaves them out is uncapped.

This version counter is the schema's own. It is not the ledger's schema version or the node
protocol version ([protocol](protocol.md)), and it moves only when the zone's schema does.
