-- The products subgraph's database. It owns the products, and which products each
-- order holds; an order is only the `order_id` key the orders subgraph owns.
CREATE TABLE tb_product (
    pk_product INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id         UUID NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    name       TEXT NOT NULL,
    price      NUMERIC(10, 2) NOT NULL
);

CREATE TABLE tb_order_line (
    order_id   UUID NOT NULL,
    fk_product INT NOT NULL REFERENCES tb_product (pk_product),
    PRIMARY KEY (order_id, fk_product)
);

CREATE VIEW v_product AS
SELECT id, jsonb_build_object('id', id, 'name', name, 'price', price) AS data
FROM tb_product;

-- The extended Order: the key, and the products this subgraph lists for it.
CREATE VIEW v_order AS
SELECT l.order_id AS id,
       jsonb_build_object(
           'id', l.order_id,
           'products', jsonb_agg(
               jsonb_build_object('id', p.id, 'name', p.name, 'price', p.price)
               ORDER BY p.pk_product)) AS data
FROM tb_order_line l
JOIN tb_product p ON p.pk_product = l.fk_product
GROUP BY l.order_id;

INSERT INTO tb_product (id, name, price) VALUES
    ('b0000000-0000-4000-8000-000000000001', 'Keyboard', 49.99),
    ('b0000000-0000-4000-8000-000000000002', 'Mouse',    19.99),
    ('b0000000-0000-4000-8000-000000000003', 'Monitor', 199.99);

-- The seeded orders (the orders subgraph's ids) and what each holds.
INSERT INTO tb_order_line (order_id, fk_product) VALUES
    ('a0000000-0000-4000-8000-000000000001', 1),
    ('a0000000-0000-4000-8000-000000000001', 2),
    ('a0000000-0000-4000-8000-000000000002', 3),
    ('a0000000-0000-4000-8000-000000000003', 1),
    ('a0000000-0000-4000-8000-000000000004', 2);

-- Volume: each bulk order but every fifth holds one product, so those every-fifth orders
-- are answered with `products: []`. Order ids match the orders seed.
INSERT INTO tb_order_line (order_id, fk_product)
SELECT ('d0000000-0000-4000-8000-' || lpad(n::text, 12, '0'))::uuid, ((n - 1) % 3) + 1
FROM generate_series(1, 896) AS n
WHERE n % 5 <> 0;
