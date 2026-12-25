// scythe:provenance v=0.22.2 backend=typescript-postgres engine=postgresql schema=sch3:59e0edaa3ac94824 queries=q1:9ff53cc56b9a2723 options=opt1:cbf29ce484222325
type PostgresJsonValue = null | string | number | boolean | Date | readonly PostgresJsonValue[] | { readonly [key: string]: undefined | PostgresJsonValue };
import type { Sql } from "postgres";


export enum UserStatus {
	Active = "active",
	Inactive = "inactive",
	Banned = "banned",
}

/** JSON object produced for get_user_as_json_row_payload. */
export interface GetUserAsJsonRowPayload {
	id: number;
	name: string;
	email: string | null;
	status: UserStatus;
	secondary_status: UserStatus | null;
	address: UserAddressJson | null;
	created_at: string;
}

/** JSON object produced for get_users_as_json_row_payload. */
export interface GetUsersAsJsonRowPayload {
	id: number;
	name: string;
	email: string | null;
	status: UserStatus;
	secondary_status: UserStatus | null;
	address: UserAddressJson | null;
	created_at: string;
}

/** JSON object produced for get_user_orders_as_json_row_payload. */
export interface GetUserOrdersAsJsonRowPayload {
	id: number;
	user_id: number;
	total: number;
	weight_kg: number | null;
	notes: string | null;
	created_at: string;
}

/** Row type for ListUserIdsByIds queries. */
export interface ListUserIdsByIdsRow {
	id: number;
}

/** Fetch all ListUserIdsByIdsRow rows. */
export async function listUserIdsByIds(
	sql: Sql,
	ids: ReadonlyArray<number>,
): Promise<ListUserIdsByIdsRow[]> {
	const rows = await sql<ListUserIdsByIdsRow[]>`
    SELECT id FROM users WHERE id = ANY(${ids}) ORDER BY id
  `;
	return rows;
}

/** Row type for ListUserIdsByStatuses queries. */
export interface ListUserIdsByStatusesRow {
	id: number;
}

/** Fetch all ListUserIdsByStatusesRow rows. */
export async function listUserIdsByStatuses(
	sql: Sql,
	statuses: ReadonlyArray<UserStatus>,
): Promise<ListUserIdsByStatusesRow[]> {
	const rows = await sql<ListUserIdsByStatusesRow[]>`
    SELECT id FROM users WHERE status = ANY(${statuses}) ORDER BY id
  `;
	return rows;
}

/** Row type for EncodeBigintList queries. */
export interface EncodeBigintListRow {
	encoded: string | null;
}

/** Fetch a single EncodeBigintListRow. */
export async function encodeBigintList(
	sql: Sql,
	p1: ReadonlyArray<number>,
): Promise<EncodeBigintListRow> {
	const rows = await sql<EncodeBigintListRow[]>`
    SELECT to_jsonb(${p1}::bigint[])::text AS encoded
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: EncodeBigintList");
	}
	return row;
}

/** Row type for EncodeTextList queries. */
export interface EncodeTextListRow {
	encoded: string | null;
}

/** Fetch a single EncodeTextListRow. */
export async function encodeTextList(
	sql: Sql,
	p1: ReadonlyArray<string>,
): Promise<EncodeTextListRow> {
	const rows = await sql<EncodeTextListRow[]>`
    SELECT to_jsonb(${p1}::text[])::text AS encoded
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: EncodeTextList");
	}
	return row;
}

/** Row type for EncodeUuidList queries. */
export interface EncodeUuidListRow {
	encoded: string | null;
}

/** Fetch a single EncodeUuidListRow. */
export async function encodeUuidList(
	sql: Sql,
	p1: ReadonlyArray<string>,
): Promise<EncodeUuidListRow> {
	const rows = await sql<EncodeUuidListRow[]>`
    SELECT to_jsonb(${p1}::uuid[])::text AS encoded
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: EncodeUuidList");
	}
	return row;
}

/** Row type for EncodeStatusList queries. */
export interface EncodeStatusListRow {
	encoded: string | null;
}

/** Fetch a single EncodeStatusListRow. */
export async function encodeStatusList(
	sql: Sql,
	p1: ReadonlyArray<UserStatus>,
): Promise<EncodeStatusListRow> {
	const rows = await sql<EncodeStatusListRow[]>`
    SELECT to_jsonb(${p1}::user_status[])::text AS encoded
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: EncodeStatusList");
	}
	return row;
}

/** Row type for EncodeNullableBigintList queries. */
export interface EncodeNullableBigintListRow {
	encoded: string | null;
}

/** Fetch a single EncodeNullableBigintListRow. */
export async function encodeNullableBigintList(
	sql: Sql,
	p1: ReadonlyArray<number | null>,
): Promise<EncodeNullableBigintListRow> {
	const rows = await sql<EncodeNullableBigintListRow[]>`
    SELECT to_jsonb(${p1}::bigint[])::text AS encoded
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: EncodeNullableBigintList");
	}
	return row;
}

/** Row type for EncodeNullableTextList queries. */
export interface EncodeNullableTextListRow {
	encoded: string | null;
}

/** Fetch a single EncodeNullableTextListRow. */
export async function encodeNullableTextList(
	sql: Sql,
	p1: ReadonlyArray<string | null>,
): Promise<EncodeNullableTextListRow> {
	const rows = await sql<EncodeNullableTextListRow[]>`
    SELECT to_jsonb(${p1}::text[])::text AS encoded
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: EncodeNullableTextList");
	}
	return row;
}

/** Row type for EncodeNullableStatusList queries. */
export interface EncodeNullableStatusListRow {
	encoded: string | null;
}

/** Fetch a single EncodeNullableStatusListRow. */
export async function encodeNullableStatusList(
	sql: Sql,
	p1: ReadonlyArray<UserStatus | null>,
): Promise<EncodeNullableStatusListRow> {
	const rows = await sql<EncodeNullableStatusListRow[]>`
    SELECT to_jsonb(${p1}::user_status[])::text AS encoded
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: EncodeNullableStatusList");
	}
	return row;
}

/** Row type for CreateOrder queries. */
export interface CreateOrderRow {
	id: number;
	user_id: number;
	total: string;
	notes: string | null;
	created_at: Date;
}

/** Fetch a single CreateOrderRow. */
export async function createOrder(
	sql: Sql,
	user_id: number,
	total: string,
	notes: string | null,
): Promise<CreateOrderRow> {
	const rows = await sql<CreateOrderRow[]>`
    INSERT INTO orders (user_id, total, notes) VALUES (${user_id}, ${total}, ${notes}) RETURNING id, user_id, total, notes, created_at
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: CreateOrder");
	}
	return row;
}

/** Row type for GetOrdersByUser queries. */
export interface GetOrdersByUserRow {
	id: number;
	total: string;
	notes: string | null;
	created_at: Date;
}

/** Fetch all GetOrdersByUserRow rows. */
export async function getOrdersByUser(
	sql: Sql,
	user_id: number,
): Promise<GetOrdersByUserRow[]> {
	const rows = await sql<GetOrdersByUserRow[]>`
    SELECT id, total, notes, created_at FROM orders WHERE user_id = ${user_id} ORDER BY created_at DESC
  `;
	return rows;
}

/** Row type for GetOrderTotal queries. */
export interface GetOrderTotalRow {
	total_sum: string | null;
}

/** Fetch a single GetOrderTotalRow. */
export async function getOrderTotal(
	sql: Sql,
	user_id: number,
): Promise<GetOrderTotalRow> {
	const rows = await sql<GetOrderTotalRow[]>`
    SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ${user_id}
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetOrderTotal");
	}
	return row;
}

/** Row type for GetOrderWeightTotal queries. */
export interface GetOrderWeightTotalRow {
	weight_total: number | null;
}

/** Fetch a single GetOrderWeightTotalRow. */
export async function getOrderWeightTotal(
	sql: Sql,
	user_id: number,
): Promise<GetOrderWeightTotalRow> {
	const rows = await sql<GetOrderWeightTotalRow[]>`
    SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = ${user_id}
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetOrderWeightTotal");
	}
	return row;
}

/** Execute a query and return the number of affected rows. */
export async function deleteOrdersByUser(
	sql: Sql,
	user_id: number,
): Promise<number> {
	const result = await sql`
    DELETE FROM orders WHERE user_id = ${user_id}
  `;
	return result.count;
}

/** Row type for GetUserById queries. */
export interface GetUserByIdRow {
	id: number;
	name: string;
	email: string | null;
	status: UserStatus;
	created_at: Date;
}

/** Fetch a single GetUserByIdRow. */
export async function getUserById(
	sql: Sql,
	id: number,
): Promise<GetUserByIdRow> {
	const rows = await sql<GetUserByIdRow[]>`
    SELECT id, name, email, status, created_at FROM users WHERE id = ${id}
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetUserById");
	}
	return row;
}

/** Row type for ListActiveUsers queries. */
export interface ListActiveUsersRow {
	id: number;
	name: string;
	email: string | null;
}

/** Fetch all ListActiveUsersRow rows. */
export async function listActiveUsers(
	sql: Sql,
	status: UserStatus,
): Promise<ListActiveUsersRow[]> {
	const rows = await sql<ListActiveUsersRow[]>`
    SELECT id, name, email FROM users WHERE status = ${status}
  `;
	return rows;
}

/** Row type for CreateUser queries. */
export interface CreateUserRow {
	id: number;
	name: string;
	email: string | null;
	status: UserStatus;
	created_at: Date;
}

/** Fetch a single CreateUserRow. */
export async function createUser(
	sql: Sql,
	name: string,
	email: string | null,
	status: UserStatus,
): Promise<CreateUserRow> {
	const rows = await sql<CreateUserRow[]>`
    INSERT INTO users (name, email, status) VALUES (${name}, ${email}, ${status}) RETURNING id, name, email, status, created_at
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: CreateUser");
	}
	return row;
}

/** Execute a query returning no rows. */
export async function updateUserEmail(
	sql: Sql,
	email: string | null,
	id: number,
): Promise<void> {
	await sql`
    UPDATE users SET email = ${email} WHERE id = ${id}
  `;
}

/** Execute a query returning no rows. */
export async function deleteUser(sql: Sql, id: number): Promise<void> {
	await sql`
    DELETE FROM users WHERE id = ${id}
  `;
}

/** Row type for GetUserOrders queries. */
export interface GetUserOrdersRow {
	id: number;
	name: string;
	total: string | null;
	notes: string | null;
}

/** Fetch all GetUserOrdersRow rows. */
export async function getUserOrders(
	sql: Sql,
	status: UserStatus,
): Promise<GetUserOrdersRow[]> {
	const rows = await sql<GetUserOrdersRow[]>`
    SELECT u.id, u.name, o.total, o.notes
FROM users u
LEFT JOIN orders o ON u.id = o.user_id
WHERE u.status = ${status}
  `;
	return rows;
}

/** Row type for CountUsersByStatus queries. */
export interface CountUsersByStatusRow {
	status: UserStatus;
	user_count: number;
}

/** Fetch a single CountUsersByStatusRow. */
export async function countUsersByStatus(
	sql: Sql,
	status: UserStatus,
): Promise<CountUsersByStatusRow> {
	const rows = await sql<CountUsersByStatusRow[]>`
    SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = ${status}
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: CountUsersByStatus");
	}
	return row;
}

/** Row type for GetUserWithTags queries. */
export interface GetUserWithTagsRow {
	id: number;
	name: string;
	tag_name: string;
}

/** Fetch all GetUserWithTagsRow rows. */
export async function getUserWithTags(
	sql: Sql,
	id: number,
): Promise<GetUserWithTagsRow[]> {
	const rows = await sql<GetUserWithTagsRow[]>`
    SELECT u.id, u.name, t.name AS tag_name
FROM users u
INNER JOIN user_tags ut ON u.id = ut.user_id
INNER JOIN tags t ON ut.tag_id = t.id
WHERE u.id = ${id}
  `;
	return rows;
}

/** Row type for SearchUsers queries. */
export interface SearchUsersRow {
	id: number;
	name: string;
	email: string | null;
}

/** Fetch all SearchUsersRow rows. */
export async function searchUsers(
	sql: Sql,
	name: string,
): Promise<SearchUsersRow[]> {
	const rows = await sql<SearchUsersRow[]>`
    SELECT id, name, email FROM users WHERE name LIKE ${name}
  `;
	return rows;
}

/** Composite type user_address. */
export interface UserAddress {
	street: string | null;
	city: string | null;
	zip: string | null;
}

// ~keep board #204: postgres.js has no adapter for a user-defined composite -- it
// hands back the driver's raw text form as a plain string. Parse it here.
export function parseUserAddress(raw: unknown): UserAddress | null {
	if (raw === null || raw === undefined) {
		return null;
	}
	const f = parseUserAddressFields(raw as string);
	return {
		street: f[0] === null ? null : f[0] as string,
		city: f[1] === null ? null : f[1] as string,
		zip: f[2] === null ? null : f[2] as string,
	};
}

function parseUserAddressFields(text: string): (string | null)[] {
	// ~keep Splits a PostgreSQL composite's text form ("(a,b,c)") into its raw field
	// tokens, honoring its escaping rules: an empty unquoted field is SQL NULL (returned as
	// null); a field needing quoting (comma, paren, quote, backslash, leading/trailing
	// space, or the empty string) is wrapped in double quotes; every other field is
	// unquoted and taken literally. Inside a quoted field `record_out` writes a literal
	// '"' as '""' and a literal '\\' as '\\\\' -- reading '""' as a closing quote both
	// truncates the value and desynchronizes every field after it. Verified against
	// PostgreSQL 16.
	const fields: (string | null)[] = [];
	const inner = text.slice(1, -1);
	let i = 0;
	const n = inner.length;
	for (;;) {
		let chars = "";
		let isNull = false;
		if (i < n && inner[i] === '"') {
			i++;
			while (i < n) {
				const c = inner[i];
				if (c === "\\" && i + 1 < n) {
					chars += inner[i + 1];
					i += 2;
				} else if (c === '"' && i + 1 < n && inner[i + 1] === '"') {
					chars += '"';
					i += 2;
				} else if (c === '"') {
					i++;
					break;
				} else {
					chars += c;
					i++;
				}
			}
		} else {
			const start = i;
			while (i < n && inner[i] !== ",") {
				i++;
			}
			chars = inner.slice(start, i);
			isNull = chars.length === 0;
		}
		fields.push(isNull ? null : chars);
		if (i < n && inner[i] === ",") {
			i++;
			continue;
		}
		break;
	}
	return fields;
}

/** JSON representation of composite type user_address. */
export interface UserAddressJson {
	street: string | null;
	city: string | null;
	zip: string | null;
}

/** Row type for GetUserProfile queries. */
export interface GetUserProfileRow {
	id: number;
	secondary_status: UserStatus | null;
	address: UserAddress | null;
}

/** Fetch a single GetUserProfileRow. */
export async function getUserProfile(
	sql: Sql,
	id: number,
): Promise<GetUserProfileRow> {
	const rows = await sql<GetUserProfileRow[]>`
    SELECT id, secondary_status, address FROM users WHERE id = ${id}
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetUserProfile");
	}
	return {
		...row,
		address: parseUserAddress(row['address']) as UserAddress | null,
	};
}

/** Row type for RoundTripUserAddress queries. */
export interface RoundTripUserAddressRow {
	address: UserAddress | null;
}

/** Fetch a single RoundTripUserAddressRow. */
export async function roundTripUserAddress(
	sql: Sql,
	address: UserAddress | null,
): Promise<RoundTripUserAddressRow> {
	const rows = await sql<RoundTripUserAddressRow[]>`
    INSERT INTO users (name, status, address)
VALUES ('Composite Parameter Round Trip', 'active', (${address === null ? sql`NULL::user_address` : sql`ROW(${address.street}, ${address.city}, ${address.zip})::user_address`}))
RETURNING address
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: RoundTripUserAddress");
	}
	return {
		...row,
		address: parseUserAddress(row['address']) as UserAddress | null,
	};
}

/** Row type for GetUserAsJson queries. */
export interface GetUserAsJsonRow {
	payload: GetUserAsJsonRowPayload | null;
}

/** Fetch a single GetUserAsJsonRow. */
export async function getUserAsJson(
	sql: Sql,
	id: number,
): Promise<GetUserAsJsonRow> {
	const rows = await sql<GetUserAsJsonRow[]>`
    SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = ${id}
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetUserAsJson");
	}
	return row;
}

/** Row type for GetUsersAsJson queries. */
export interface GetUsersAsJsonRow {
	payload: Array<GetUsersAsJsonRowPayload> | null;
}

/** Fetch a single GetUsersAsJsonRow. */
export async function getUsersAsJson(sql: Sql): Promise<GetUsersAsJsonRow> {
	const rows = await sql<GetUsersAsJsonRow[]>`
    SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetUsersAsJson");
	}
	return row;
}

/** Row type for GetUserOrdersAsJson queries. */
export interface GetUserOrdersAsJsonRow {
	payload: Array<GetUserOrdersAsJsonRowPayload | null> | null;
}

/** Fetch a single GetUserOrdersAsJsonRow. */
export async function getUserOrdersAsJson(
	sql: Sql,
	id: number,
): Promise<GetUserOrdersAsJsonRow> {
	const rows = await sql<GetUserOrdersAsJsonRow[]>`
    SELECT json_agg(o.* ORDER BY o.id) AS payload
FROM users u
LEFT JOIN orders o ON o.user_id = u.id
WHERE u.id = ${id}
GROUP BY u.id
  `;
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetUserOrdersAsJson");
	}
	return row;
}
