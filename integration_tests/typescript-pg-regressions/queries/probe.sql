-- @name CountItems
-- @returns :one
SELECT COUNT(*) AS n FROM probe_items;

-- @name SumQty
-- @returns :one
SELECT SUM(qty) AS total FROM probe_items;

-- @name ItemRowNumbers
-- @returns :many
SELECT row_number() OVER (ORDER BY id) AS n FROM probe_items;

-- @name CreatedDays
-- @returns :many
SELECT created_at::date AS day FROM probe_items;

-- @name IdsNotIn
-- @returns :many
SELECT id FROM probe_items WHERE id <> ALL($1::text[]);

-- @name ListThreads
-- @returns :many
SELECT "createdAt", "ownerId" FROM probe_threads;

-- @name InsertItem
-- @returns :batch
INSERT INTO probe_items (id, qty, label, doc) VALUES ($1, $2, $3, $4);

-- @name FindByLabel
-- @returns :many
-- @optional label
SELECT id FROM probe_items WHERE label = $1;

-- @name SetDoc
-- @returns :exec
UPDATE probe_items SET doc = $1 WHERE id = $2;

-- @name GetDoc
-- @returns :one
SELECT doc FROM probe_items WHERE id = $1;

-- @name UnnestTags
-- @returns :many
SELECT t.x FROM unnest($1::text[]) AS t(x);

-- @name RankItems
-- @returns :many
SELECT ts_rank(to_tsvector('english', label), plainto_tsquery('english', $1)) AS rank FROM probe_items;

-- @name ExpandJson
-- @returns :many
SELECT jsonb_path_query(doc, '$[*]') AS element FROM probe_items;

-- @name SplitTags
-- @returns :many
SELECT string_to_array('a,b', ',') AS parts;

-- @name SeriesSelect
-- @returns :many
SELECT generate_series(1, 3) AS n;
