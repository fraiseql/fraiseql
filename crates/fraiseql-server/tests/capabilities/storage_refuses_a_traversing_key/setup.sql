CREATE SCHEMA app;

CREATE TABLE app.tb_note (id uuid PRIMARY KEY);

CREATE VIEW app.v_note AS SELECT id, jsonb_build_object('id', id) AS data FROM app.tb_note;
