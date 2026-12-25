-- Queries against sql/torture/schema.sql. See that file's header for why
-- this schema and these queries exist and what they are (and are not) used
-- for.

-- @name GetWidget
-- @returns :one
SELECT "widgetId", "type", "class", "fn", "end", children, "my col", "with-dash", "2fa", tags, statuses, home_address, metadata, external_id, status, scheduled_at
FROM "torture_widgets"
WHERE "widgetId" = $1;

-- @name ListWidgetsByStatus
-- @returns :many
SELECT "widgetId", "type", tags, statuses, status FROM "torture_widgets" WHERE status = $1;

-- @name CreateWidget
-- @returns :one
INSERT INTO "torture_widgets" ("type", "class", "fn", "end", children, tags, statuses, home_address, metadata, external_id, status)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
RETURNING "widgetId", scheduled_at;

-- @name DeleteWidget
-- @returns :exec_rows
DELETE FROM "torture_widgets" WHERE "widgetId" = $1;

-- @name InsertLists
-- @returns :exec
INSERT INTO torture_lists (colors, moods, blobs, ints, bigints, floats, flags, words, ids, amounts, days, times, instants)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13);

-- @name InsertOtherLists
-- @returns :exec
INSERT INTO torture_lists (matrix, spans, hosts) VALUES ($1, $2, $3);

-- @name SelectLists
-- @returns :many
SELECT id, color, colors, moods, addresses, ints, words, matrix FROM torture_lists ORDER BY id;

-- @name ListsByColor
-- @returns :many
SELECT id FROM torture_lists WHERE color = $1;

-- @name ListsByColors
-- @returns :many
SELECT id FROM torture_lists WHERE color = ANY($1);

-- @name ListsBySpans
-- @returns :many
SELECT id FROM torture_lists WHERE span = ANY($1);

-- @name ListsByHosts
-- @returns :many
SELECT id FROM torture_lists WHERE host = ANY($1);

-- @name InsertListsBatch
-- @returns :batch
INSERT INTO torture_lists (colors, ints, words) VALUES ($1, $2, $3);

-- A self-join that projects only the parent's columns, so the child row has none.
-- @name ListPeerLists
-- @returns :grouped
-- @group_by torture_lists.id
SELECT a.id, a.color FROM torture_lists a JOIN torture_lists b ON b.id <> a.id;

-- @name ListsByOptionalColor
-- @optional color
-- @returns :many
SELECT id FROM torture_lists WHERE color = $1;
