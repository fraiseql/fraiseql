# Refusals written in SQL

A rule that lives in the database can refuse a request and name itself, so the client
shows the right message. The rule raises `insufficient_privilege` (SQLSTATE `42501`) with
the message `forbidden:<identifier>`:

```sql
CREATE FUNCTION app.fn_order_totals(p_region_id uuid)
RETURNS SETOF jsonb LANGUAGE plpgsql STABLE AS $$
BEGIN
    IF NOT app.caller_may_read_region(p_region_id) THEN
        RAISE EXCEPTION 'forbidden:region' USING ERRCODE = '42501';
    END IF;
    RETURN QUERY SELECT ...;
END $$;
```

The request is answered as refused, not as a server fault, on every transport, for a
read (a view or a function root) and a mutation alike:

| Transport | Answer |
|---|---|
| `/graphql`, SSE | HTTP `403`; `{"message": "Access denied", "code": "FORBIDDEN", "extensions": {"identifier": "region"}}` |
| REST | `403 {"error": {"code": "FORBIDDEN", "message": "Access denied", "details": {"identifier": "region"}}}` |
| MCP | an error result whose text is `{"errors": [<the /graphql error>]}` |
| gRPC, Arrow Flight | `PERMISSION_DENIED`, message `Access denied`, metadata `x-fraiseql-identifier: region` |
| the admin SQL console | `FORBIDDEN`, its message naming `forbidden:region` |

A client maps the identifier to a message of its own, the way it maps a failed mutation's
`errors[].identifier` ([mutation response](../architecture/mutation-response.md)), so one
rule can refuse a read and a write with the same identifier.

## What counts as a refusal

Only the exact shape, read from the error's own `MESSAGE`:

- the SQLSTATE is `42501`;
- the message is `forbidden:` followed by the identifier, and nothing else;
- the identifier is a translation key, `^[a-z][a-z0-9_]*$`, of at most 63 bytes.

Anything else stays what it was: a database fault, HTTP `500` `DATABASE_ERROR`, its text
replaced when `[security.error_sanitization]` is on. That includes PostgreSQL's own
`permission denied for table …` (a role the operator has to grant something to),
`forbidden:Region`, `forbidden:region extra`, and `forbidden:region` raised under another
SQLSTATE. The error's `DETAIL` and `HINT` never reach the client, refusal or not.

An authored `not_found:<identifier>` that answers `404` is tracked in #3310.
