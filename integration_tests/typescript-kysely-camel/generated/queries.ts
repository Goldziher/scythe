// scythe:provenance v=0.22.2 backend=typescript-kysely engine=postgresql schema=sch3:59e0edaa3ac94824 queries=q1:b8f7b752270e69e5 options=opt1:304531517b9a94ef
// scythe: this file was generated with field_case = "camelCase".
// Kysely does not remap rows -- register CamelCasePlugin on your Kysely
// instance or every field below reads back undefined at runtime:
//   new Kysely({ dialect, plugins: [new CamelCasePlugin()] })
import { type QueryExecutorProvider, sql } from "kysely";


export const UserStatusValues = {
	Active: "active",
	Inactive: "inactive",
	Banned: "banned",
} as const;

export type UserStatus = typeof UserStatusValues[keyof typeof UserStatusValues];

/** Composite type user_address. */
export interface UserAddress {
	street: string | null;
	city: string | null;
	zip: string | null;
}

// ~keep board #204: whatever driver this wraps has no adapter for a user-defined
// composite -- it hands back the raw text form as a plain string.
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

export function encodeUserAddress(value: UserAddress | null): string | null {
	if (value === null) return null;
	const text = (field: unknown, length?: number): string => {
		if (!(field instanceof Date)) return String(field);
		if (length === undefined) return field.toISOString();
		// `timestamp` and `date` hold the local wall clock, as the driver reads and binds them.
		return new Date(field.getTime() - field.getTimezoneOffset() * 60000).toISOString().slice(0, length);
	};
	const encode = (field: unknown, length?: number): string => {
		if (field === null || field === undefined) return "";
		const raw = text(field, length);
		if (raw === "" || /[(),\"\\\s]/.test(raw)) {
			return `"${raw.replaceAll("\\", "\\\\").replaceAll('\"', '\"\"')}"`;
		}
		return raw;
	};
	return `(${encode(value.street)},${encode(value.city)},${encode(value.zip)})`;
}

/** JSON representation of composite type user_address. */
export interface UserAddressJson {
	street: string | null;
	city: string | null;
	zip: string | null;
}

/** JSON object produced for get_user_as_json_row_payload. */
export interface GetUserAsJsonRowPayload {
	id: number;
	name: string;
	email: string | null;
	status: UserStatus;
	secondaryStatus: UserStatus | null;
	address: UserAddressJson | null;
	createdAt: string;
}

/** JSON object produced for get_users_as_json_row_payload. */
export interface GetUsersAsJsonRowPayload {
	id: number;
	name: string;
	email: string | null;
	status: UserStatus;
	secondaryStatus: UserStatus | null;
	address: UserAddressJson | null;
	createdAt: string;
}

/** JSON object produced for get_user_orders_as_json_row_payload. */
export interface GetUserOrdersAsJsonRowPayload {
	id: number;
	userId: number;
	total: number;
	weightKg: number | null;
	notes: string | null;
	createdAt: string;
}

/** Row type for ListUserIdsByIds queries. */
export interface ListUserIdsByIdsRow {
	id: number;
}

/** Fetch all ListUserIdsByIdsRow rows. */
export async function listUserIdsByIds(
	db: QueryExecutorProvider,
	ids: ReadonlyArray<number>,
): Promise<ListUserIdsByIdsRow[]> {
	const result = await sql<ListUserIdsByIdsRow>`SELECT id FROM users WHERE id = ANY(${ids}) ORDER BY id`.execute(db);
	return result.rows;
}

/** Row type for ListUserIdsByStatuses queries. */
export interface ListUserIdsByStatusesRow {
	id: number;
}

/** Fetch all ListUserIdsByStatusesRow rows. */
export async function listUserIdsByStatuses(
	db: QueryExecutorProvider,
	statuses: ReadonlyArray<UserStatus>,
): Promise<ListUserIdsByStatusesRow[]> {
	const result = await sql<ListUserIdsByStatusesRow>`SELECT id FROM users WHERE status = ANY(${statuses}) ORDER BY id`.execute(db);
	return result.rows;
}

/** Row type for EncodeBigintList queries. */
export interface EncodeBigintListRow {
	encoded: string | null;
}

/** Fetch a single EncodeBigintListRow. */
export async function encodeBigintList(
	db: QueryExecutorProvider,
	p1: ReadonlyArray<number>,
): Promise<EncodeBigintListRow> {
	const result = await sql<EncodeBigintListRow>`SELECT to_jsonb(${p1}::bigint[])::text AS encoded`.execute(db);
	const row = result.rows[0];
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
	db: QueryExecutorProvider,
	p1: ReadonlyArray<string>,
): Promise<EncodeTextListRow> {
	const result = await sql<EncodeTextListRow>`SELECT to_jsonb(${p1}::text[])::text AS encoded`.execute(db);
	const row = result.rows[0];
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
	db: QueryExecutorProvider,
	p1: ReadonlyArray<string>,
): Promise<EncodeUuidListRow> {
	const result = await sql<EncodeUuidListRow>`SELECT to_jsonb(${p1}::uuid[])::text AS encoded`.execute(db);
	const row = result.rows[0];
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
	db: QueryExecutorProvider,
	p1: ReadonlyArray<UserStatus>,
): Promise<EncodeStatusListRow> {
	const result = await sql<EncodeStatusListRow>`SELECT to_jsonb(${p1}::user_status[])::text AS encoded`.execute(db);
	const row = result.rows[0];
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
	db: QueryExecutorProvider,
	p1: ReadonlyArray<number | null>,
): Promise<EncodeNullableBigintListRow> {
	const result = await sql<EncodeNullableBigintListRow>`SELECT to_jsonb(${p1}::bigint[])::text AS encoded`.execute(db);
	const row = result.rows[0];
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
	db: QueryExecutorProvider,
	p1: ReadonlyArray<string | null>,
): Promise<EncodeNullableTextListRow> {
	const result = await sql<EncodeNullableTextListRow>`SELECT to_jsonb(${p1}::text[])::text AS encoded`.execute(db);
	const row = result.rows[0];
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
	db: QueryExecutorProvider,
	p1: ReadonlyArray<UserStatus | null>,
): Promise<EncodeNullableStatusListRow> {
	const result = await sql<EncodeNullableStatusListRow>`SELECT to_jsonb(${p1}::user_status[])::text AS encoded`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: EncodeNullableStatusList");
	}
	return row;
}

/** Row type for CreateOrder queries. */
export interface CreateOrderRow {
	id: number;
	userId: number;
	total: string;
	notes: string | null;
	createdAt: Date;
}

/** Fetch a single CreateOrderRow. */
export async function createOrder(
	db: QueryExecutorProvider,
	userId: number,
	total: string,
	notes: string | null,
): Promise<CreateOrderRow> {
	const result = await sql<CreateOrderRow>`INSERT INTO orders (user_id, total, notes) VALUES (${userId}, ${total}, ${notes}) RETURNING id, user_id, total, notes, created_at`.execute(db);
	const row = result.rows[0];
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
	createdAt: Date;
}

/** Fetch all GetOrdersByUserRow rows. */
export async function getOrdersByUser(
	db: QueryExecutorProvider,
	userId: number,
): Promise<GetOrdersByUserRow[]> {
	const result = await sql<GetOrdersByUserRow>`SELECT id, total, notes, created_at FROM orders WHERE user_id = ${userId} ORDER BY created_at DESC`.execute(db);
	return result.rows;
}

/** Row type for GetOrderTotal queries. */
export interface GetOrderTotalRow {
	totalSum: string | null;
}

/** Fetch a single GetOrderTotalRow. */
export async function getOrderTotal(
	db: QueryExecutorProvider,
	userId: number,
): Promise<GetOrderTotalRow> {
	const result = await sql<GetOrderTotalRow>`SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ${userId}`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetOrderTotal");
	}
	return row;
}

/** Row type for GetOrderWeightTotal queries. */
export interface GetOrderWeightTotalRow {
	weightTotal: number | null;
}

/** Fetch a single GetOrderWeightTotalRow. */
export async function getOrderWeightTotal(
	db: QueryExecutorProvider,
	userId: number,
): Promise<GetOrderWeightTotalRow> {
	const result = await sql<GetOrderWeightTotalRow>`SELECT SUM(weight_kg) AS weight_total FROM orders WHERE user_id = ${userId}`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetOrderWeightTotal");
	}
	return row;
}

/** Execute a query and return the number of affected rows. */
export async function deleteOrdersByUser(
	db: QueryExecutorProvider,
	userId: number,
): Promise<number> {
	const result = await sql`DELETE FROM orders WHERE user_id = ${userId}`.execute(db);
	return Number(result.numAffectedRows ?? 0n);
}

/** Row type for GetUserById queries. */
export interface GetUserByIdRow {
	id: number;
	name: string;
	email: string | null;
	status: UserStatus;
	createdAt: Date;
}

/** Fetch a single GetUserByIdRow. */
export async function getUserById(
	db: QueryExecutorProvider,
	id: number,
): Promise<GetUserByIdRow> {
	const result = await sql<GetUserByIdRow>`SELECT id, name, email, status, created_at FROM users WHERE id = ${id}`.execute(db);
	const row = result.rows[0];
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
	db: QueryExecutorProvider,
	status: UserStatus,
): Promise<ListActiveUsersRow[]> {
	const result = await sql<ListActiveUsersRow>`SELECT id, name, email FROM users WHERE status = ${status}`.execute(db);
	return result.rows;
}

/** Row type for CreateUser queries. */
export interface CreateUserRow {
	id: number;
	name: string;
	email: string | null;
	status: UserStatus;
	createdAt: Date;
}

/** Fetch a single CreateUserRow. */
export async function createUser(
	db: QueryExecutorProvider,
	name: string,
	email: string | null,
	status: UserStatus,
): Promise<CreateUserRow> {
	const result = await sql<CreateUserRow>`INSERT INTO users (name, email, status) VALUES (${name}, ${email}, ${status}) RETURNING id, name, email, status, created_at`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: CreateUser");
	}
	return row;
}

/** Execute a query returning no rows. */
export async function updateUserEmail(
	db: QueryExecutorProvider,
	email: string | null,
	id: number,
): Promise<void> {
	await sql`UPDATE users SET email = ${email} WHERE id = ${id}`.execute(db);
}

/** Execute a query returning no rows. */
export async function deleteUser(
	db: QueryExecutorProvider,
	id: number,
): Promise<void> {
	await sql`DELETE FROM users WHERE id = ${id}`.execute(db);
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
	db: QueryExecutorProvider,
	status: UserStatus,
): Promise<GetUserOrdersRow[]> {
	const result = await sql<GetUserOrdersRow>`SELECT u.id, u.name, o.total, o.notes
FROM users u
LEFT JOIN orders o ON u.id = o.user_id
WHERE u.status = ${status}`.execute(db);
	return result.rows;
}

/** Row type for CountUsersByStatus queries. */
export interface CountUsersByStatusRow {
	status: UserStatus;
	userCount: number;
}

/** Fetch a single CountUsersByStatusRow. */
export async function countUsersByStatus(
	db: QueryExecutorProvider,
	status: UserStatus,
): Promise<CountUsersByStatusRow> {
	const result = await sql<CountUsersByStatusRow>`SELECT status, COUNT(*) AS user_count FROM users GROUP BY status HAVING status = ${status}`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: CountUsersByStatus");
	}
	return row;
}

/** Row type for GetUserWithTags queries. */
export interface GetUserWithTagsRow {
	id: number;
	name: string;
	tagName: string;
}

/** Fetch all GetUserWithTagsRow rows. */
export async function getUserWithTags(
	db: QueryExecutorProvider,
	id: number,
): Promise<GetUserWithTagsRow[]> {
	const result = await sql<GetUserWithTagsRow>`SELECT u.id, u.name, t.name AS tag_name
FROM users u
INNER JOIN user_tags ut ON u.id = ut.user_id
INNER JOIN tags t ON ut.tag_id = t.id
WHERE u.id = ${id}`.execute(db);
	return result.rows;
}

/** Row type for SearchUsers queries. */
export interface SearchUsersRow {
	id: number;
	name: string;
	email: string | null;
}

/** Fetch all SearchUsersRow rows. */
export async function searchUsers(
	db: QueryExecutorProvider,
	name: string,
): Promise<SearchUsersRow[]> {
	const result = await sql<SearchUsersRow>`SELECT id, name, email FROM users WHERE name LIKE ${name}`.execute(db);
	return result.rows;
}

/** Row type for GetUserProfile queries. */
export interface GetUserProfileRow {
	id: number;
	secondaryStatus: UserStatus | null;
	address: UserAddress | null;
}

/** Fetch a single GetUserProfileRow. */
export async function getUserProfile(
	db: QueryExecutorProvider,
	id: number,
): Promise<GetUserProfileRow> {
	const result = await sql<GetUserProfileRow>`SELECT id, secondary_status, address FROM users WHERE id = ${id}`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetUserProfile");
	}
	return {
		...row,
		address: parseUserAddress(row.address) as UserAddress | null,
	};
}

/** Row type for RoundTripUserAddress queries. */
export interface RoundTripUserAddressRow {
	address: UserAddress | null;
}

/** Fetch a single RoundTripUserAddressRow. */
export async function roundTripUserAddress(
	db: QueryExecutorProvider,
	address: UserAddress | null,
): Promise<RoundTripUserAddressRow> {
	const result = await sql<RoundTripUserAddressRow>`INSERT INTO users (name, status, address)
VALUES ('Composite Parameter Round Trip', 'active', (${encodeUserAddress(address)}::user_address))
RETURNING address`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: RoundTripUserAddress");
	}
	return {
		...row,
		address: parseUserAddress(row.address) as UserAddress | null,
	};
}

/** Row type for GetUserAsJson queries. */
export interface GetUserAsJsonRow {
	payload: GetUserAsJsonRowPayload | null;
}

/** Fetch a single GetUserAsJsonRow. */
export async function getUserAsJson(
	db: QueryExecutorProvider,
	id: number,
): Promise<GetUserAsJsonRow> {
	const result = await sql<GetUserAsJsonRow>`SELECT row_to_json(u.*) AS payload FROM users u WHERE u.id = ${id}`.execute(db);
	const row = result.rows[0];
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
export async function getUsersAsJson(
	db: QueryExecutorProvider,
): Promise<GetUsersAsJsonRow> {
	const result = await sql<GetUsersAsJsonRow>`SELECT jsonb_agg(u.* ORDER BY u.id) AS payload FROM users u`.execute(db);
	const row = result.rows[0];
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
	db: QueryExecutorProvider,
	id: number,
): Promise<GetUserOrdersAsJsonRow> {
	const result = await sql<GetUserOrdersAsJsonRow>`SELECT json_agg(o.* ORDER BY o.id) AS payload
FROM users u
LEFT JOIN orders o ON o.user_id = u.id
WHERE u.id = ${id}
GROUP BY u.id`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetUserOrdersAsJson");
	}
	return row;
}

/** Row type for GetMultipleUnderscoreAlias queries. */
export interface GetMultipleUnderscoreAliasRow {
	multipleUnderscoreAlias: number;
}

/** Fetch a single GetMultipleUnderscoreAliasRow. */
export async function getMultipleUnderscoreAlias(
	db: QueryExecutorProvider,
	id: number,
): Promise<GetMultipleUnderscoreAliasRow> {
	const result = await sql<GetMultipleUnderscoreAliasRow>`SELECT id AS multiple_underscore_alias FROM users WHERE id = ${id}`.execute(db);
	const row = result.rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetMultipleUnderscoreAlias");
	}
	return row;
}
