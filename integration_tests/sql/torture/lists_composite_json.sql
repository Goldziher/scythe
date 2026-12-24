-- Lists of composite and JSON values, apart from torture.sql because
-- typescript-postgres does not type-check them: postgres.js types no such
-- parameter. Every other backend compiles both files.

-- @name InsertAddresses
-- @returns :exec
INSERT INTO torture_lists (addresses) VALUES ($1);

-- @name UpdateDocs
-- @returns :exec_rows
UPDATE torture_lists SET docs = $1 WHERE id = $2;

-- @name ListsByDocs
-- @returns :many
SELECT id FROM torture_lists WHERE doc = ANY($1);
