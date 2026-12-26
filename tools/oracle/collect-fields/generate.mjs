// Answer every case with graphql-js, into expected.json: the oracle FraiseQL's selection
// normaliser is held to (crates/fraiseql-core/tests/selection_tree_oracle.rs).
//
//   node generate.mjs           write expected.json
//   node generate.mjs --check   exit 1 when expected.json differs from what it would write
//
// A case is a document over an SDL schema: the vendored graphql-js documents
// (vendor/graphql-js.json, from extract.mjs) and FraiseQL's own (cases.json). For each one:
//
// - `valid`: whether graphql-js validates it. Only a valid document is collected.
// - One run per combination of the Boolean values its variables can take (at most 8), and per
//   choice of member at its abstract positions, so each `@skip`/`@include`/`@defer` condition
//   and each member's fragments are answered.
// - The root value is built from the document: every object holds each field the document
//   selects on its type under the field's name, and its type under `__typename`. A list holds
//   one element per member of its type (at least two). graphql-js answers it with its default
//   resolvers, as FraiseQL answers a stored document.
// - The answer, made canonical: the initial `data`, and every deferred payload as
//   `{ path, label, data }`, its path the deferred fragment's plus any `subPath`.
// - `shared`: each field graphql-js's own execution plan puts under two or more `@defer`s
//   (`buildExecutionPlan`'s filtered defer-usage set), as `{ path, key, labels }`. Which of them
//   delivers it depends on which is released first, so the Rust test accepts any one of them.
// - `skip`, on a case no run is made for, as `{ category, reason }`: graphql-js does not parse it
//   (`unparsed`), it is a subscription (`subscription`), or it asks for introspection, which
//   FraiseQL answers outside the normaliser (`introspection`).
//
// A schema FraiseQL could not serve as written is renamed first (ROOT_RENAMES): FraiseQL's root
// query type is always `Query`. The rename is applied to the schema and to its cases' documents
// at the type names only, graphql-js answers the renamed document, and the case records the
// rename and the document as written. Every renamed document is checked to differ from the
// original in those names alone, token for token.
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';

import {
  GraphQLDeferDirective,
  GraphQLSchema,
  GraphQLStreamDirective,
  Kind,
  Lexer,
  Source,
  TokenKind,
  buildSchema,
  experimentalExecuteIncrementally,
  getNamedType,
  isAbstractType,
  isEnumType,
  isListType,
  isNonNullType,
  isObjectType,
  isScalarType,
  parse,
  specifiedDirectives,
  validate,
  validateExecutionArgs,
  visit,
} from 'graphql';
import { collectFields, collectSubfields } from 'graphql/execution/collectFields.js';
import { buildExecutionPlan } from 'graphql/execution/incremental/buildExecutionPlan.js';

const here = new URL('.', import.meta.url);
const read = (path) => readFileSync(new URL(path, here), 'utf8');
const pinned = JSON.parse(read('package.json')).dependencies.graphql;
const vendor = JSON.parse(read('vendor/graphql-js.json'));
const local = JSON.parse(read('cases.json'));

const sdl = { ...vendor.schemas };
for (const file of readdirSync(new URL('schemas/', here))) {
  if (file.endsWith('.graphql')) sdl[file.slice(0, -'.graphql'.length)] = read(`schemas/${file}`);
}

// Schemas whose root query type FraiseQL could not serve under its own name.
const ROOT_RENAMES = { directives: { from: 'TestType', to: 'Query' } };

// `text` with every type name `from` (a named type, or a type definition's name) spelled `to`.
function renameType(text, from, to) {
  const starts = [];
  visit(parse(text), {
    NamedType(node) {
      if (node.name.value === from) starts.push(node.name.loc.start);
    },
    ObjectTypeDefinition(node) {
      if (node.name.value === from) starts.push(node.name.loc.start);
    },
  });
  let out = text;
  for (const at of starts.sort((a, b) => b - a)) out = out.slice(0, at) + to + out.slice(at + from.length);
  assertOnlyRenamed(text, out, from, to);
  return out;
}

// Every token of `text`, with the text before it.
function tokens(text) {
  const lexer = new Lexer(new Source(text));
  const out = [];
  let end = 0;
  for (let t = lexer.advance(); t.kind !== TokenKind.EOF; t = lexer.advance()) {
    out.push({ kind: t.kind, value: t.value ?? null, before: text.slice(end, t.start) });
    end = t.end;
  }
  out.push({ kind: TokenKind.EOF, value: null, before: text.slice(end) });
  return out;
}

// `renamed` differs from `original` only where a `from` name became `to`, and no `from` is left.
function assertOnlyRenamed(original, renamed, from, to) {
  const a = tokens(original);
  const b = tokens(renamed);
  const fail = (why) => {
    throw new Error(`the rename ${from} → ${to} changed more than the type name: ${why}`);
  };
  if (a.length !== b.length) fail('the token count');
  a.forEach((t, i) => {
    const u = b[i];
    if (t.kind !== u.kind || t.before !== u.before) fail(`token ${i}`);
    const same = t.value === u.value;
    const renamedHere = t.kind === TokenKind.NAME && t.value === from && u.value === to;
    if (!same && !renamedHere) fail(`token ${i}: ${t.value} → ${u.value}`);
    if (u.kind === TokenKind.NAME && u.value === from) fail(`a ${from} is left at token ${i}`);
  });
}

for (const [name, { from, to }] of Object.entries(ROOT_RENAMES)) {
  sdl[name] = renameType(sdl[name], from, to);
}

const schemas = {};
function schemaNamed(name) {
  if (!schemas[name]) {
    const built = buildSchema(sdl[name]);
    schemas[name] = new GraphQLSchema({
      ...built.toConfig(),
      directives: [...specifiedDirectives, GraphQLDeferDirective, GraphQLStreamDirective],
    });
  }
  return schemas[name];
}

// The types a normaliser needs: each object's fields (a leaf as null, else the named type),
// each interface's and union's possible types, and the root operation types.
function typeMap(schema) {
  const objects = {};
  const abstracts = {};
  for (const type of Object.values(schema.getTypeMap())) {
    if (type.name.startsWith('__')) continue;
    if (isObjectType(type)) {
      const fields = {};
      for (const field of Object.values(type.getFields())) {
        const named = getNamedType(field.type);
        fields[field.name] = isScalarType(named) || isEnumType(named) ? null : named.name;
      }
      objects[type.name] = fields;
    } else if (isAbstractType(type)) {
      abstracts[type.name] = schema.getPossibleTypes(type).map((t) => t.name);
    }
  }
  return {
    query: schema.getQueryType()?.name ?? null,
    mutation: schema.getMutationType()?.name ?? null,
    subscription: schema.getSubscriptionType()?.name ?? null,
    objects,
    abstracts,
  };
}

// Every field selection reachable from `sets`, through every fragment whatever its type
// condition, grouped by field name.
function fieldsByName(sets, fragments, seen = new Set()) {
  const out = new Map();
  const visit = (set) => {
    for (const selection of set.selections) {
      if (selection.kind === Kind.FIELD) {
        const name = selection.name.value;
        if (!out.has(name)) out.set(name, []);
        if (selection.selectionSet) out.get(name).push(selection.selectionSet);
      } else if (selection.kind === Kind.INLINE_FRAGMENT) {
        visit(selection.selectionSet);
      } else if (selection.kind === Kind.FRAGMENT_SPREAD) {
        const name = selection.name.value;
        if (fragments[name] && !seen.has(name)) {
          seen.add(name);
          visit(fragments[name].selectionSet);
          seen.delete(name);
        }
      }
    }
  };
  sets.forEach(visit);
  return out;
}

// A value of `type` for the selection `sets`. `choice` picks the member at a singular abstract
// position; `counter` numbers the leaves so every one differs.
function materialise(schema, type, sets, fragments, choice, counter, depth = 0) {
  if (isNonNullType(type)) return materialise(schema, type.ofType, sets, fragments, choice, counter, depth);
  if (isListType(type)) {
    const named = getNamedType(type);
    const members = isAbstractType(named) ? schema.getPossibleTypes(named).length : 1;
    const length = Math.max(2, members);
    return Array.from({ length }, (_, i) =>
      materialise(schema, type.ofType, sets, fragments, choice + i, counter, depth),
    );
  }
  if (isScalarType(type)) {
    counter.n += 1;
    switch (type.name) {
      case 'Int': return counter.n;
      case 'Float': return counter.n + 0.5;
      case 'Boolean': return counter.n % 2 === 0;
      case 'ID': return String(counter.n);
      default: return `${type.name}-${counter.n}`;
    }
  }
  if (isEnumType(type)) return type.getValues()[0].value;
  if (depth > 12) return null;
  const object = isAbstractType(type)
    ? schema.getPossibleTypes(type)[choice % schema.getPossibleTypes(type).length]
    : type;
  const value = { __typename: object.name };
  const fields = object.getFields();
  for (const [name, below] of fieldsByName(sets, fragments)) {
    if (!fields[name]) continue;
    value[name] = materialise(schema, fields[name].type, below, fragments, choice, counter, depth + 1);
  }
  return value;
}

// The member choices worth a run: one per member of the widest abstract type in the schema
// (at most 4), so every member is chosen at every singular abstract position.
function choices(schema) {
  let widest = 1;
  for (const type of Object.values(schema.getTypeMap())) {
    if (isAbstractType(type) && !type.name.startsWith('__')) {
      widest = Math.max(widest, schema.getPossibleTypes(type).length);
    }
  }
  return Array.from({ length: Math.min(widest, 4) }, (_, i) => i);
}

// Each combination of values for the operation's Boolean variables (at most 8); every other
// variable is left to its default.
function variableSets(operation) {
  const booleans = (operation.variableDefinitions ?? [])
    .filter((d) => getNamedTypeName(d.type) === 'Boolean')
    .map((d) => d.variable.name.value)
    .slice(0, 3);
  return Array.from({ length: 2 ** booleans.length }, (_, mask) =>
    Object.fromEntries(booleans.map((name, i) => [name, Boolean(mask & (1 << i))])),
  );
}
function getNamedTypeName(node) {
  return node.kind === Kind.NAMED_TYPE ? node.name.value : getNamedTypeName(node.type);
}

// Each field graphql-js's execution plan delivers under two or more `@defer`s, walking `root`
// the way graphql-js executes it: the fields collected at each object, split by
// `buildExecutionPlan` under the defer-usage set of the group the object is delivered in.
function sharedDefers(args) {
  const validated = validateExecutionArgs(args);
  if (!('schema' in validated)) return [];
  const { schema, fragments, variableValues, operation, hideSuggestions } = validated;
  const out = [];
  const label = (usage) => usage.label ?? null;
  const object = (type, grouped, value, path, parent) => {
    const plan = buildExecutionPlan(grouped, parent);
    for (const [set, fields] of [[parent, plan.groupedFieldSet], ...plan.newGroupedFieldSets]) {
      for (const [key, details] of fields) {
        if (set.size >= 2) out.push({ path, key, labels: [...set].map(label) });
        const field = type.getFields()[details[0].node.name.value];
        if (field) below(field.type, details, value?.[details[0].node.name.value], [...path, key], set);
      }
    }
  };
  const below = (type, details, value, path, set) => {
    if (value === null || value === undefined) return;
    if (isNonNullType(type)) return below(type.ofType, details, value, path, set);
    if (isListType(type)) {
      value.forEach((item, i) => below(type.ofType, details, item, [...path, i], set));
      return;
    }
    const named = getNamedType(type);
    if (!isObjectType(named) && !isAbstractType(named)) return;
    const runtime = isAbstractType(named) ? schema.getType(value.__typename) : named;
    const { groupedFieldSet } = collectSubfields(schema, fragments, variableValues, runtime, details, hideSuggestions);
    object(runtime, groupedFieldSet, value, path, set);
  };
  const rootType = schema.getRootType(operation.operation);
  const { groupedFieldSet } = collectFields(schema, fragments, variableValues, rootType, operation.selectionSet, hideSuggestions);
  object(rootType, groupedFieldSet, args.rootValue, [], new Set());
  return out;
}

async function answer(schema, document, rootValue, variableValues, operationName) {
  const result = await experimentalExecuteIncrementally({
    schema,
    document,
    rootValue,
    variableValues,
    operationName,
  });
  const errors = [];
  const deferred = [];
  const pending = new Map();
  const take = (payload) => {
    for (const p of payload.pending ?? []) pending.set(p.id, p);
    for (const e of payload.errors ?? []) errors.push(e.message);
    for (const entry of payload.incremental ?? []) {
      for (const e of entry.errors ?? []) errors.push(e.message);
      const group = pending.get(entry.id);
      if (!entry.data) continue;
      const path = [...group.path, ...(entry.subPath ?? [])];
      const label = group.label ?? null;
      const held = deferred.find((d) => JSON.stringify(d.path) === JSON.stringify(path) && d.label === label);
      if (held) Object.assign(held.data, entry.data);
      else deferred.push({ path, label, data: { ...entry.data } });
    }
    for (const c of payload.completed ?? []) for (const e of c.errors ?? []) errors.push(e.message);
  };
  if (!('initialResult' in result)) {
    take(result);
    return { data: result.data ?? null, deferred, errors, shared: [] };
  }
  take(result.initialResult);
  for await (const next of result.subsequentResults) take(next);
  const shared = sharedDefers({ schema, document, rootValue, variableValues, operationName });
  return { data: result.initialResult.data ?? null, deferred, errors, shared };
}

const out = [];
const usedSchemas = new Set();
for (const c of [...vendor.cases, ...local.cases]) {
  const schema = schemaNamed(c.schema);
  usedSchemas.add(c.schema);
  const head = { id: c.id, source: c.source ?? 'FraiseQL (cases.json)', title: c.title, schema: c.schema };
  let document;
  try {
    document = parse(c.document);
  } catch (e) {
    out.push({ ...head, document: c.document, valid: false, runs: [], skip: { category: 'unparsed', reason: `graphql-js does not parse it: ${e.message}` } });
    continue;
  }
  const rename = ROOT_RENAMES[c.schema];
  const text = rename ? renameType(c.document, rename.from, rename.to) : c.document;
  if (text !== c.document) {
    head.rewritten = `root type ${rename.from} → ${rename.to}: FraiseQL's root query type is always ${rename.to}`;
    head.original = c.document;
    document = parse(text);
  }
  const valid = validate(schema, document).length === 0;
  const operations = document.definitions.filter((d) => d.kind === Kind.OPERATION_DEFINITION);
  const operation = operations[0];
  const entry = { ...head, document: text, valid, runs: [] };
  const introspects = operation?.selectionSet.selections.some(
    (s) => s.kind === Kind.FIELD && s.name.value.startsWith('__') && s.name.value !== '__typename',
  );
  if (valid && introspects) {
    entry.skip = { category: 'introspection', reason: 'it asks for introspection, which FraiseQL answers outside the normaliser' };
  } else if (valid && operation.operation !== 'subscription') {
    const operationName = operations.length > 1 ? operation.name?.value : undefined;
    const fragments = Object.fromEntries(
      document.definitions
        .filter((d) => d.kind === Kind.FRAGMENT_DEFINITION)
        .map((d) => [d.name.value, d]),
    );
    const rootType = schema.getRootType(operation.operation);
    const seen = new Set();
    for (const choice of choices(schema)) {
      const root = materialise(schema, rootType, [operation.selectionSet], fragments, choice, { n: 0 });
      const key = JSON.stringify(root);
      if (seen.has(key)) continue;
      seen.add(key);
      for (const variables of variableSets(operation)) {
        const got = await answer(schema, document, root, variables, operationName);
        entry.runs.push({ variables, operationName: operationName ?? null, root, ...got });
      }
    }
  } else if (valid) {
    entry.skip = { category: 'subscription', reason: 'a subscription: answered by an event, not executed here' };
  }
  out.push(entry);
}

const types = Object.fromEntries([...usedSchemas].sort().map((name) => [name, typeMap(schemaNamed(name))]));
const expected = `${JSON.stringify({ graphqlJs: pinned, note: 'Generated by generate.mjs. Do not edit.', types, cases: out }, null, 1)}\n`;
const target = new URL('expected.json', here);
if (process.argv.includes('--check')) {
  let current = '';
  try {
    current = readFileSync(target, 'utf8');
  } catch {}
  if (current !== expected) {
    console.error('expected.json is not what generate.mjs writes: run `node generate.mjs` and review the diff');
    process.exit(1);
  }
  console.log('expected.json is current');
} else {
  writeFileSync(target, expected);
  const runs = out.reduce((n, c) => n + c.runs.length, 0);
  const errored = out.reduce((n, c) => n + c.runs.filter((r) => r.errors.length > 0).length, 0);
  console.log(`${out.length} cases (${out.filter((c) => c.valid).length} valid), ${runs} runs, ${errored} with errors`);
}
