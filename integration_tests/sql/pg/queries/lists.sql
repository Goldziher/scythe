-- @name ListUserIdsByIds
-- @returns :many
SELECT id FROM users WHERE id = ANY($1) ORDER BY id;

-- @name ListUserIdsByStatuses
-- @returns :many
SELECT id FROM users WHERE status = ANY($1) ORDER BY id;

-- @name EncodeBigintList
-- @returns :one
SELECT to_jsonb($1::bigint[])::text AS encoded;

-- @name EncodeTextList
-- @returns :one
SELECT to_jsonb($1::text[])::text AS encoded;

-- @name EncodeUuidList
-- @returns :one
SELECT to_jsonb($1::uuid[])::text AS encoded;

-- @name EncodeStatusList
-- @returns :one
SELECT to_jsonb($1::user_status[])::text AS encoded;
