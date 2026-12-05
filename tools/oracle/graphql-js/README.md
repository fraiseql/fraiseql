# graphql-js differential oracle

FraiseQL and [graphql-js](https://github.com/graphql/graphql-js), the GraphQL reference
implementation, answer the same documents over the same schema and the same rows. Where
they disagree, FraiseQL is usually wrong. The oracle runs the comparison, so a spec
regression is caught by executing documents, not by reading code.

## What it runs

- **Targeted cases** (`lib/cases.js`): one document per spec behaviour (introspection,
  aliases and field merging, fragments, `@skip`/`@include`, variable and input coercion,
  enums, custom scalars, operation selection, null propagation, syntax, and validation
  on the mutation root).
- **A seeded random corpus** (`lib/fuzz.js`): 4000 documents for each of the seeds 11
  and 12. About 15% are mutated to break one validation rule each (`mut:<rule>` tags).
  Every tenth document that declares a variable and is not mutated also gets a sibling
  with one declaration dropped (`mut:dropVarDef`, § 5.8.3), about 290 per seed.
  The generator is a pure function of its seed, so every machine gets the same documents.
- **An introspection diff**: the full introspection query against both servers, one line
  per differing schema key, type or directive.
- **The graphql-http audit** (GraphQL-over-HTTP spec) against FraiseQL. Only `warn` and
  `error` results count.
- **One probe per restriction** listed in [`docs/graphql-conformance.md`](../../../docs/graphql-conformance.md)
  (`lib/conformance.js`). Each probe must be refused with its row's `extensions.code`,
  and a table row without a probe is a finding. Probes run over POST, GET, SSE and
  WebSocket (`graphql-transport-ws`). A control probe sends a shape inside the subset
  and must not be refused, so a server refusing everything cannot pass a row.
- **Validation probes** for spec rules over a transport the differential cannot see:
  over WebSocket, a second root field and an undeclared field. Each must answer with
  the code the server gives a §5.3.1 document over POST, measured each run. An unknown
  subscription is the control.

The reference server (`lib/reference.js`) serves `fixture/schema.graphql`, the SDL that
FraiseQL is expected to expose for `fixture/schema.json`. It resolves against the same
database rows, implementing the `where`, `orderBy`, `limit` and `offset` arguments
directly. Its custom scalars coerce as their `@specifiedBy` references define
(`lib/scalars.js`). Messages and error counts are never compared.

The fixture's one mutation, `touchPost`, calls `fn_touch_post`, which changes nothing and
returns the post. Both servers therefore keep reading the same rows, and the reference
resolves the mutation as it resolves `post`. Mutations need the change-log outbox, so
`run.sh` runs `fraiseql setup` on the fixture database before any server starts.

## Outcomes and metrics

Every document ends in one of three outcomes:

- **Agreement** with graphql-js.
- **A documented refusal**: no data, and every error carries a code the conformance
  document lists, in `extensions.code`.
- **A divergence.**

The oracle reports:

| Metric | Target |
|---|---|
| Agreement on the supported subset (valid documents not refused as documented) | 100% |
| Invalid documents executed (graphql-js rejects them, FraiseQL answers) | 0 |
| Undocumented divergences (any other outcome that differs) | 0 |
| Error-format divergences (a key beside `message`, `locations`, `path`, `extensions`) | 0 |
| Conformance probe findings (a listed restriction not refused as listed, or a validation probe not answered as validation) | 0 |

With a baseline present, each metric line also shows its change from the baseline, and
whether that change is better or worse.

## The baseline

`baseline.json` records:

- each document's fingerprint, with its issue set or its documented refusal;
- each introspection line;
- each audit finding;
- each restriction finding.

The gate is equality in both directions:

- **A disagreement not in the baseline** is a regression, and the run fails. It prints
  the document and both responses.
- **A baseline entry that no longer occurs** is progress, and the run fails until the
  baseline records it. Rerun with `--bless` and commit `baseline.json` in the same change.

The baseline can therefore only shrink toward full agreement, and every change to it is
a reviewed diff.

If FraiseQL's generated API changes on purpose (a new filter operator, say), regenerate
the expected SDL with `node oracle.js --server <url> --bless-sdl`, review the
`fixture/schema.graphql` diff, then re-bless.

## Running it

```bash
make oracle-graphql-js            # build, then the oracle (needs Docker)
make oracle-graphql-js-selftest   # proves the gate goes red (below)
make oracle-graphql-js-bless      # re-records baseline.json, with the same build
tools/oracle/graphql-js/run.sh --report /tmp/oracle.json   # every disagreement, both responses
```

`run.sh` starts four servers over one database, all built from the same binary:

- the fixture;
- the fixture with a complexity ceiling of 5;
- the fixture with trusted documents in strict mode;
- the fixture serving the subscription in `fixture/subscriptions.json`. It is kept off
  the first server, so the differential compares a schema the reference SDL describes
  in full.

It reads the following:

| Variable | Meaning |
|---|---|
| `FRAISEQL_CLI`, `FRAISEQL_SERVER` | The binaries under test. Default: `target/debug/*`. |
| `ORACLE_ADMIN_URL` | A PostgreSQL URL allowed to create databases. When unset, a throwaway PostgreSQL 18 container is started and removed on exit. |
| `ORACLE_PRIVATE_MODULE` | A module exporting `{ cases, mutations }`: extra targeted cases, and replacements for fuzz mutation slots by name. Kept outside the repository, and run against its own `--baseline`. |

In CI, `.github/workflows/dagger-oracle.yml` runs the Dagger function `graphql-js-oracle`
(`.dagger/oracle.go`) on every push: the same script against the integration legs'
PostgreSQL 18 service, then `--selftest`.

The binaries are debug builds, each package built on its own, with the toolchain
`rust-toolchain.toml` pins (the MSRV). The CI leg builds them so, and the `make` targets
build them the same way. The baseline holds for that build shape only: bless with it
(`make oracle-graphql-js-bless`), not with a release build.

Exit codes: 0 means the run matches the baseline; 1 means the gate failed; 2 means the
harness itself failed.

A failed run names each disagreement that changed, one line per entry, and prints its
document and both responses after it (the first 25 of each kind; `--report` has the
rest):

- `MOVED <hash>: <old labels> -> <new labels>`: a document the baseline lists now
  disagrees differently;
- `NEW <hash> <labels>`: a document the baseline does not list now disagrees;
- `GONE <hash> <labels>`: a document the baseline lists no longer disagrees, progress
  the baseline has not recorded yet.

The run ends with a hint: if every entry it lists is intended, run
`make oracle-graphql-js-bless` and commit `baseline.json` with the change; otherwise fix
the engine. A moved or new entry is a change in how FraiseQL
answers, so blessing it is a claim that the new answer is right.

## Self-test

`run.sh --selftest` checks that the gate can fail, against a server that matches the
baseline:

- Every gate site fails when the baseline is changed by one entry, and names that entry.
  The gate sites are disagreements, introspection, audit and restriction findings, each
  in both directions, plus a changed corpus.
- One baseline entry's labels are changed. The run must report exactly one moved entry,
  from the changed labels to the measured ones, and nothing new or gone.
- That failed run must print the bless hint, and the passing run must not.
- A proxy in front of FraiseQL starts executing documents that carry an unknown directive.
  They must be reported, and nothing else.
- The proxy returns one wrong value. Exactly the affected documents must be reported.
- The proxy refuses the depth and page-size restrictions as documented. Exactly those two
  probe findings must clear, and those refusals must count as documented.
- The proxy moves every error code into `extensions.code`. Error-format divergences must
  fall, and an unlisted code must document nothing.
- The subscription probes are pointed at a server serving no subscription. The control
  probe must report the shape inside the subset as refused.
- A validation probe is given the validation code, a restriction's code, a parse error,
  an open subscription and a closed socket. Only the first may pass.
- A probe narrowed to one code is given each of its row's codes. Every code but its own
  must be a finding. This check runs first, before the server is measured.

## Measuring a fix

Build the change, then run the oracle against it. The metric lines show the delta from
the baseline:

```bash
make oracle-graphql-js
```

A fix that removes divergences fails the run as unrecorded progress until
`make oracle-graphql-js-bless` records it. The `baseline.json` diff is then part of the change.
