-- The users subgraph's database: it owns the users, keyed by a UUID `id`.
CREATE TABLE tb_user (
    pk_user    INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id         UUID NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    identifier TEXT NOT NULL UNIQUE,
    name       TEXT NOT NULL,
    email      TEXT NOT NULL
);

CREATE VIEW v_user AS
SELECT id,
       jsonb_build_object('id', id, 'identifier', identifier, 'name', name, 'email', email)
           AS data
FROM tb_user;

CREATE FUNCTION fn_create_user(p_identifier text, p_name text, p_email text)
RETURNS TABLE(succeeded boolean, state_changed boolean, error_class text, status_detail text,
               http_status smallint, message text, entity_id uuid, entity_type text,
               entity jsonb, updated_fields text[], cascade jsonb, error_detail jsonb,
               metadata jsonb)
LANGUAGE plpgsql AS $$
DECLARE v_id uuid;
BEGIN
    INSERT INTO tb_user (identifier, name, email) VALUES (p_identifier, p_name, p_email)
    ON CONFLICT (identifier) DO UPDATE SET name = excluded.name, email = excluded.email
    RETURNING id INTO v_id;
    RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
        (SELECT data FROM v_user WHERE id = v_id), v_id, 'User');
END $$;

CREATE FUNCTION fn_update_user(p_id uuid, p_name text)
RETURNS TABLE(succeeded boolean, state_changed boolean, error_class text, status_detail text,
               http_status smallint, message text, entity_id uuid, entity_type text,
               entity jsonb, updated_fields text[], cascade jsonb, error_detail jsonb,
               metadata jsonb)
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE tb_user SET name = p_name WHERE id = p_id;
    IF NOT FOUND THEN
        RETURN QUERY SELECT * FROM fraiseql.mutation_err('not_found', 'no user ' || p_id);
        RETURN;
    END IF;
    RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
        (SELECT data FROM v_user WHERE id = p_id), p_id, 'User');
END $$;

-- The ids the orders subgraph's seed rows reference.
INSERT INTO tb_user (id, identifier, name, email) VALUES
    ('550e8400-e29b-41d4-a716-446655440001', 'alice@example.com', 'Alice', 'alice@example.com'),
    ('550e8400-e29b-41d4-a716-446655440002', 'bob@example.com',   'Bob',   'bob@example.com'),
    ('550e8400-e29b-41d4-a716-446655440003', 'carol@example.com', 'Carol', 'carol@example.com');

-- Volume, so a read through the router batches entity keys: 897 users (900 with the hand
-- rows, under the 1000 keys a subgraph resolves in one batch) whose ids the orders
-- subgraph's seed computes the same way.
INSERT INTO tb_user (id, identifier, name, email)
SELECT ('c0000000-0000-4000-8000-' || lpad(n::text, 12, '0'))::uuid,
       'bulk-user-' || n || '@example.com',
       'Bulk User ' || n,
       'bulk-user-' || n || '@example.com'
FROM generate_series(1, 897) AS n;
