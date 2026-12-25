-- Extra objects for the backends that run the runtime checks on top of
-- sql/pg/schema.sql. Keep comments free of semicolons, as in that file.
CREATE TYPE rt_mood AS ENUM ('happy', 'sad');
CREATE TYPE rt_point AS (x INT, label TEXT);

CREATE TABLE rt_docs (
    id SERIAL PRIMARY KEY,
    parent_id INT REFERENCES rt_docs (id),
    name TEXT NOT NULL,
    doc JSONB NOT NULL DEFAULT '{}',
    extra JSONB,
    raw JSON,
    tags JSONB[],
    addr INET,
    mood rt_mood,
    score INT,
    spot rt_point
);
