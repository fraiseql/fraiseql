# Input field rules

A field of an input type can declare rules, and the server holds every value written at the
field to them. A value that breaks a rule is refused before the mutation's SQL function
runs. The error names the field's path and the rule, never the value.

## Declaring rules

Python, on an `@fraiseql.input` field:

```python
from typing import Annotated

import fraiseql
from fraiseql import rule


@fraiseql.input
class CreateUserInput:
    email: Annotated[str, fraiseql.field(rules=[rule.email(), rule.length(max=255)])]
    age: Annotated[int | None, fraiseql.field(rules=[rule.range(min=0, max=150)])] = None
    handle: Annotated[
        str,
        fraiseql.field(rules=[rule.pattern("[a-z0-9_]+", message="lowercase letters, digits and _")]),
    ]
```

TypeScript, in the field's `rules` option:

```ts
import { input, rule } from "fraiseql";

input("CreateUserInput", [
  { name: "email", type: "String", nullable: false, rules: [rule.email(), rule.length({ max: 255 })] },
  { name: "age", type: "Int", nullable: true, rules: [rule.range({ min: 0, max: 150 })] },
]);
```

In `schema.json` the rules are an input field's `validation_rules`, in the compiled spelling:

```json
{"name": "email", "type": "String", "nullable": false,
 "validation_rules": [{"type": "email"}, {"type": "length", "value": {"min": null, "max": 255}}]}
```

Only the fields of an `input_types` entry carry rules. The other SDKs have no rules option
yet; the [support matrix](../../sdks/official/README.md) lists the gap.

## The rules

| Rule (Python / TypeScript) | Compiled `type` | Field types | A value keeps it when |
|----------------------------|-----------------|-------------|-----------------------|
| `email()` | `email` | `String`, `ID` | it is an email address |
| `phone()` | `phone` | `String`, `ID` | it is an E.164 number: `+`, then 2 to 15 digits, the first not 0 |
| `pattern(regex, message=)` | `pattern` | `String`, `ID` | the **whole** value matches `regex`, as if written `^(?:regex)$` |
| `length(min=, max=)` | `length` | `String`, `ID` | it has between `min` and `max` characters (not bytes), inclusive |
| `range(min=, max=)` | `range` | `Int`, `Float` | it lies between `min` and `max`, inclusive |
| `one_of_values([...])` / `oneOfValues([...])` | `enum` | `String`, `ID` | it is one of the values |
| `luhn()` | `checksum` (`luhn`) | `String`, `ID` | it passes the Luhn checksum (payment card numbers) |
| `mod97()` | `checksum` (`mod97`) | `String`, `ID` | it passes ISO 7064 MOD 97-10 (IBANs) |
| `all_of(...)` / `allOf(...)` | `all` | as its rules | it keeps every one of the rules |
| `any_of(...)` / `anyOf(...)` | `any` | as its rules | it keeps at least one of the rules |

A field's rules apply in the order declared, and the first one broken is the one reported.
On a list field every item is held to them, and the path names the item
(`input.tags[1]`). On a localized field every label is held to them, whichever shape the
client wrote, and the path names the locale (`input.name.fr-FR`). A `null` is not checked:
whether a field may be null is its type's business.

The compiler checks every rule against its field's type, and so does the server when it
loads the artifact: `length` on an `Int`, or a `range` whose `min` exceeds its `max`, does
not compile.

## Where rules hold

A value is checked wherever a write takes it: a GraphQL mutation (argument or variable),
REST, gRPC, MCP, an async operation and the functions bridge. They all reach the same
check. An input type used as a query's argument holds its values to the same rules.

The refusal is a validation error whose message ends ``at `input.email` breaks the
field's `email` rule``, with `input.email` as the error's `path`. A `pattern` rule's
`message` is appended.

## Introspection

`__InputValue.validationRules` publishes each field's rules as the server applies them:
`ruleType`, `pattern` (anchored, `^(?:…)$`, so a client checking with it accepts what the
server accepts), `patternMessage`, `min`, `max`, `allowedValues`, `algorithm`, and `rules`
(the inner rules of `all` and `any`). Every member is present, `null` where the rule has
none.

## What is refused

Each of these is refused by name at compile and at load:

- `required`: declare the field non-null instead, and add `length` with `min: 1` to refuse
  an empty string.
- `cross_field`, `one_of`, `any_of`, `conditional_required`, `required_if_absent`: they
  read several fields of the input object, so no one field declares them. Rules on an input
  type are #3335.
- Rules on an operation's own argument: take the value in an input type, or check it in the
  SQL function. Rules on arguments are #3336.
- Rules on a custom scalar: declare them on the input fields of the scalar's base type.
  Rules on custom scalars are #3337.
- Rules on an output field, a crud type's included, and on a `types` entry marked
  `is_input`: declare the type under `input_types`. A crud type's generated
  `Create…Input` and `Update…Input` carrying its fields' rules is #3339.

The generated clients do not check rules before sending (#3338): the server is where they
hold.
