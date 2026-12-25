-- @name BatchInsertDocNames
-- @returns :batch
INSERT INTO rt_docs (name) VALUES ($1);

-- @name BatchInsertDocs
-- @returns :batch
INSERT INTO rt_docs (name, doc, extra) VALUES ($1, $2, $3);

-- @name BatchTouchDocs
-- @returns :batch
UPDATE rt_docs SET score = COALESCE(score, 0) + 1;

-- @name InsertDoc
-- @returns :one
INSERT INTO rt_docs (name, doc, extra, raw, tags, addr, mood, score, parent_id)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
RETURNING id, name, doc, extra, raw, addr, mood, score;

-- @name CountDocsNamed
-- @optional name
-- @optional score
-- @optional mood
-- @returns :one
SELECT COUNT(*) AS total FROM rt_docs WHERE name = $1 AND score = $2 AND mood = $3;

-- @name EncodeJsonbList
-- @returns :one
SELECT to_jsonb($1::jsonb[])::text AS encoded;

-- @name EncodePointList
-- @returns :one
SELECT to_jsonb($1::rt_point[])::text AS encoded;

-- @name EncodeNullablePointList
-- @nullable_elements $1
-- @returns :one
SELECT to_jsonb($1::rt_point[])::text AS encoded;

-- @name EncodePrecastMoodList
-- @returns :one
SELECT to_jsonb($1::text[]::rt_mood[])::text AS encoded;

-- @name ListDocIdsBySpots
-- @returns :many
SELECT id FROM rt_docs WHERE spot = ANY($1) ORDER BY id;

-- @name SetDocSpot
-- @returns :exec
UPDATE rt_docs SET spot = $1 WHERE name = $2;

-- @name ListParentDocs
-- @returns :grouped
-- @group_by rt_docs.id
SELECT p.id, p.name FROM rt_docs p JOIN rt_docs c ON c.parent_id = p.id ORDER BY p.id, c.id;
