-- The orders subgraph's database. It owns the orders; a user is only the `user_id` an
-- order carries, the key the users subgraph owns.
CREATE TABLE tb_order (
    pk_order INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id       UUID NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    user_id  UUID NOT NULL,
    status   TEXT NOT NULL,
    total    NUMERIC(10, 2) NOT NULL
);

CREATE VIEW v_order AS
SELECT id,
       user_id,
       jsonb_build_object('id', id, 'user_id', user_id, 'status', status, 'total', total,
                          'user', jsonb_build_object('id', user_id)) AS data
FROM tb_order;

-- The extended User: the key, and the orders this subgraph holds for it.
CREATE VIEW v_user AS
SELECT user_id AS id,
       jsonb_build_object(
           'id', user_id,
           'orders', jsonb_agg(
               jsonb_build_object('id', id, 'user_id', user_id, 'status', status,
                                  'total', total, 'user', jsonb_build_object('id', user_id))
               ORDER BY pk_order)) AS data
FROM tb_order
GROUP BY user_id;

CREATE FUNCTION fn_create_order(p_user_id uuid, p_status text, p_total double precision)
RETURNS TABLE(succeeded boolean, state_changed boolean, error_class text, status_detail text,
               http_status smallint, message text, entity_id uuid, entity_type text,
               entity jsonb, updated_fields text[], cascade jsonb, error_detail jsonb,
               metadata jsonb)
LANGUAGE plpgsql AS $$
DECLARE v_id uuid;
BEGIN
    INSERT INTO tb_order (user_id, status, total) VALUES (p_user_id, p_status, p_total)
    RETURNING id INTO v_id;
    RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
        (SELECT data FROM v_order WHERE id = v_id), v_id, 'Order');
END $$;

-- Every hand-written user has orders, so each resolves `orders` through `_entities`.
INSERT INTO tb_order (id, user_id, status, total) VALUES
    ('a0000000-0000-4000-8000-000000000001', '550e8400-e29b-41d4-a716-446655440001', 'completed',  99.99),
    ('a0000000-0000-4000-8000-000000000002', '550e8400-e29b-41d4-a716-446655440001', 'pending',   149.99),
    ('a0000000-0000-4000-8000-000000000003', '550e8400-e29b-41d4-a716-446655440002', 'completed', 249.99),
    ('a0000000-0000-4000-8000-000000000004', '550e8400-e29b-41d4-a716-446655440003', 'pending',    59.99);

-- Volume: 896 orders (900 with the hand rows, under the 1000 keys a subgraph resolves in
-- one batch) over bulk users 1 to 800, so bulk users 801 to 897 hold none and are
-- answered with `orders: []`. Ids and user ids match the users and products seeds.
INSERT INTO tb_order (id, user_id, status, total)
SELECT ('d0000000-0000-4000-8000-' || lpad(n::text, 12, '0'))::uuid,
       ('c0000000-0000-4000-8000-' || lpad((((n - 1) % 800) + 1)::text, 12, '0'))::uuid,
       CASE WHEN n % 2 = 0 THEN 'completed' ELSE 'pending' END,
       (n % 500) + 0.99
FROM generate_series(1, 896) AS n;
