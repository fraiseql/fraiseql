// Extract the documents of graphql-js's CollectFields, field-merging and @defer tests into
// vendor/graphql-js.json, from a checkout of graphql-js at the tag package.json pins.
//
//   node extract.mjs <graphql-js checkout>
//
// Only documents and the SDL schemas the tests declare are taken: they are data, used under
// graphql-js's MIT licence (NOTICE.md). What each document answers is not taken from the tests
// (their root values are code): generate.mjs computes it by running graphql-js itself.
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const root = process.argv[2];
if (!root) {
  console.error('usage: node extract.mjs <graphql-js checkout>');
  process.exit(2);
}
const pinned = JSON.parse(readFileSync(new URL('./package.json', import.meta.url))).dependencies
  .graphql;
const checkedOut = JSON.parse(readFileSync(join(root, 'package.json'))).version;
if (checkedOut !== pinned) {
  console.error(`the checkout is graphql-js ${checkedOut}; package.json pins ${pinned}`);
  process.exit(2);
}

// The string literal starting at `at` (a template without `${`, or a quoted string), and the
// offset after it; null when there is none or it interpolates.
function literal(text, at) {
  while (/\s/.test(text[at])) at += 1;
  const quote = text[at];
  if (!['`', "'", '"'].includes(quote)) return null;
  let out = '';
  for (let i = at + 1; i < text.length; i += 1) {
    const ch = text[i];
    if (ch === '\\') {
      const next = text[i + 1];
      out += next === 'n' ? '\n' : next;
      i += 1;
    } else if (quote === '`' && ch === '$' && text[i + 1] === '{') {
      return null;
    } else if (ch === quote) {
      return { value: out, end: i + 1 };
    } else {
      out += ch;
    }
  }
  return null;
}

// Each `it('title', ...)` block of `text`: its title and its source up to the next `it(`.
function blocks(text) {
  const starts = [...text.matchAll(/^\s*it\(/gm)].map((m) => m.index + m[0].length);
  return starts.map((start, n) => {
    const title = literal(text, start);
    const end = n + 1 < starts.length ? starts[n + 1] : text.length;
    return { title: title?.value ?? '', body: text.slice(start, end), start };
  });
}

// Every literal first argument of a call to one of `callees` in `body`.
function calls(body, callees, argument = 0) {
  const out = [];
  const pattern = new RegExp(`\\b(${callees.join('|')})\\(`, 'g');
  for (const m of body.matchAll(pattern)) {
    let at = m.index + m[0].length;
    if (argument === 1) {
      const comma = body.indexOf(',', at);
      if (comma < 0) continue;
      at = comma + 1;
    }
    const lit = literal(body, at);
    if (lit) out.push({ callee: m[1], value: lit.value });
  }
  return out;
}

function read(path) {
  return readFileSync(join(root, path), 'utf8');
}

const schemas = {};
const cases = [];
const skipped = [];
const sources = {
  collectFields: 'src/execution/__tests__/collectFields-test.ts',
  directives: 'src/execution/__tests__/directives-test.ts',
  'union-interface': 'src/execution/__tests__/union-interface-test.ts',
  defer: 'src/execution/incremental/__tests__/defer-test.ts',
  overlapping: 'src/validation/__tests__/OverlappingFieldsCanBeMergedRule-test.ts',
};
function add(suite, title, document, schema) {
  const id = `${suite}#${cases.filter((c) => c.suite === suite).length}`;
  cases.push({ id, suite, source: `graphql-js ${pinned} ${sources[suite]}`, title, schema, document });
}

// CollectFields: one schema, documents through `collectRootFields`.
{
  const path = 'src/execution/__tests__/collectFields-test.ts';
  const text = read(path);
  schemas['collect-fields'] = calls(text, ['buildSchema'])[0].value;
  for (const { title, body } of blocks(text)) {
    for (const { value } of calls(body, ['collectRootFields'])) add('collectFields', title, value, 'collect-fields');
  }
}

// Directives: the schema is code (schemas/directives.graphql), documents through executeTestQuery.
{
  const text = read('src/execution/__tests__/directives-test.ts');
  for (const { title, body } of blocks(text)) {
    for (const { value } of calls(body, ['executeTestQuery'])) add('directives', title, value, 'directives');
  }
}

// Unions and interfaces: the schema is code (schemas/union-interface.graphql). Tests on another
// schema (`schemaWithSearchable`, a local `schema2`) are skipped: their schemas are code too.
{
  const text = read('src/execution/__tests__/union-interface-test.ts');
  for (const { title, body } of blocks(text)) {
    if (/schemaWithSearchable|schema2|new GraphQLSchema/.test(body)) {
      skipped.push({ suite: 'union-interface', title, reason: 'a schema built in code inside the test' });
      continue;
    }
    for (const { value } of calls(body, ['parse'])) add('union-interface', title, value, 'union-interface');
  }
}

// @defer: the main schema is code (schemas/defer.graphql); `cancellationSchema` is SDL.
{
  const text = read('src/execution/incremental/__tests__/defer-test.ts');
  schemas['defer-cancellation'] = calls(text, ['buildSchema'])[0].value;
  for (const { title, body } of blocks(text)) {
    const schema = body.includes('completeCancellation(') ? 'defer-cancellation' : 'defer';
    for (const { value } of calls(body, ['parse'])) add('defer', title, value, schema);
  }
}

// OverlappingFieldsCanBeMerged: the harness's SDL schema, or one the test builds from SDL.
{
  const harness = read('src/validation/__tests__/harness.ts');
  const at = harness.indexOf('export const testSchema');
  schemas['validation-harness'] = calls(harness.slice(at), ['buildSchema'])[0].value;
  const text = read('src/validation/__tests__/OverlappingFieldsCanBeMergedRule-test.ts');
  let local = 0;
  for (const { title, body, start } of blocks(text)) {
    for (const { value } of calls(body, ['expectValid', 'expectErrors'])) {
      add('overlapping', title, value, 'validation-harness');
    }
    const withSchema = calls(body, ['expectValidWithSchema', 'expectErrorsWithSchema'], 1);
    if (withSchema.length === 0) continue;
    // A test that builds no schema of its own uses the one its `describe` declares: the
    // last `buildSchema` before it.
    let sdl = calls(body, ['buildSchema']);
    if (sdl.length === 0) sdl = calls(text.slice(0, start), ['buildSchema']).slice(-1);
    if (sdl.length !== 1) {
      skipped.push({ suite: 'overlapping', title, reason: 'its schema is not one SDL literal in the test' });
      continue;
    }
    const name = `overlapping-${local}`;
    local += 1;
    schemas[name] = sdl[0].value;
    for (const { value } of withSchema) add('overlapping', title, value, name);
  }
}

const out = {
  source: `graphql-js ${pinned}`,
  note: 'Generated by extract.mjs from graphql-js test files (MIT, NOTICE.md). Do not edit.',
  schemas,
  cases,
  skipped,
};
writeFileSync(new URL('./vendor/graphql-js.json', import.meta.url), `${JSON.stringify(out, null, 2)}\n`);
console.log(`${cases.length} documents, ${Object.keys(schemas).length} SDL schemas, ${skipped.length} tests skipped`);
