# Selection-tree oracle

FraiseQL collects an operation's selection once, into a typed tree
(`fraiseql_core::graphql::selection_tree`): which fields each value is answered with, given the
document's fragments, `@skip`/`@include`, repeated keys and `@defer`. This oracle holds that
collection to graphql-js, the reference implementation, case by case.

## What it runs

- **graphql-js's own cases.** `extract.mjs` lifts the documents (and the SDL schemas) of
  graphql-js's tests of `CollectFields`, directives, unions and interfaces, `@defer` and the
  `OverlappingFieldsCanBeMerged` rule into `vendor/graphql-js.json`. The schemas those tests
  build in code are transcribed in `schemas/`. They are used under graphql-js's MIT licence
  (`NOTICE.md`).
- **FraiseQL's own** (`cases.json`): abstract positions as FraiseQL serves them, and #2543.

`generate.mjs` answers every case with graphql-js, into `expected.json`: whether it is valid,
and for each member choice and each combination of its Boolean variables, a root value built
from the document and what graphql-js delivers for it, at once and deferred. Nothing in
`expected.json` is written by hand.

`crates/fraiseql-core/tests/selection_tree_oracle.rs` parses each valid case with FraiseQL's
parser, collects it with `selection_tree::normalise` and answers it with `selection_tree::shape`
over the same root value. The initial `data` must equal graphql-js's byte for byte, key order
included, and the deferred payloads must be the same set. The Rust test reads only
`expected.json`, so it needs no Node.

Three things `generate.mjs` records beside the answers:

- **Renamed roots.** FraiseQL's root query type is always `Query`. A schema whose root has
  another name (`ROOT_RENAMES`: the directives tests' `TestType`) is renamed, in the schema and
  in its cases' documents, at the type names only. graphql-js answers the renamed document. The
  case keeps the document as written under `original`, and the rename is checked token by token
  to change nothing else.
- **Skipped cases**, each under `skip` with a category: graphql-js does not parse it
  (`unparsed`: fragment arguments), it is a subscription, or it asks for introspection, which
  FraiseQL answers outside the normaliser. The Rust test pins how many cases, valid cases, runs
  and skipped cases per category there are.
- **Shared deferred fields** (`shared`): each field graphql-js's own execution plan puts under
  two or more `@defer`s. graphql-js delivers such a field with whichever is released first, which
  depends on resolver timing. Where a run differs from graphql-js only in which of those groups
  carries such a field, the Rust test accepts any one of them, delivered once. It pins the cases
  that need this.

## Regenerating

```bash
cd tools/oracle/collect-fields
npm ci --ignore-scripts
# the documents, from a graphql-js checkout at the pinned version
gh api repos/graphql/graphql-js/tarball/v$(node -p "require('./package.json').dependencies.graphql") > /tmp/gjs.tgz
mkdir /tmp/gjs && tar xzf /tmp/gjs.tgz -C /tmp/gjs --strip-components=1
node extract.mjs /tmp/gjs
# the answers
node generate.mjs            # or --check: exit 1 when expected.json is stale
```

Moving to another graphql-js version is a change to `package.json`, then both steps, and a
review of the diff in `expected.json`.
