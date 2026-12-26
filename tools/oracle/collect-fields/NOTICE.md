# Notice

`vendor/graphql-js.json` holds documents and SDL schemas taken from the test files of
[graphql-js](https://github.com/graphql/graphql-js) at the version `package.json` pins, by
`extract.mjs`:

- `src/execution/__tests__/collectFields-test.ts`
- `src/execution/__tests__/directives-test.ts`
- `src/execution/__tests__/union-interface-test.ts`
- `src/execution/incremental/__tests__/defer-test.ts`
- `src/validation/__tests__/OverlappingFieldsCanBeMergedRule-test.ts` and `harness.ts`

`schemas/defer.graphql`, `schemas/directives.graphql` and `schemas/union-interface.graphql` are
transcribed from the schemas those tests build in code. graphql-js is distributed under the
following licence:

```text
MIT License

Copyright (c) GraphQL Contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
