// scythe:provenance v=0.23.0 backend=typescript-snowflake engine=snowflake schema=sch3:c91500313602fb46 queries=q1:4bc3d50da85e2742 options=opt1:cbf29ce484222325
import type { Binds, Connection } from "snowflake-sdk";

function normalizeRow(row: Record<string, unknown>): Record<string, unknown> {
	return Object.fromEntries(
		Object.entries(row).map(([key, value]) => [key.toLowerCase(), value]),
	);
}


/** Execute a query returning no rows. */
export async function createOrder(
	conn: Connection,
	user_id: number,
	total: number,
	notes: string | null,
): Promise<void> {
	await new Promise<void>((resolve, reject) => {
		conn.execute({ sqlText: `INSERT INTO orders (user_id, total, notes) VALUES (?, ?, ?)`, binds: [user_id, total, notes] as unknown as Binds, complete: (err) => err ? reject(err) : resolve() });
	});
}

/** Row type for GetOrdersByUser queries. */
export interface GetOrdersByUserRow {
	id: number;
	total: number;
	notes: string | null;
	created_at: string;
}

/** Fetch all GetOrdersByUserRow rows. */
export async function getOrdersByUser(
	conn: Connection,
	user_id: number,
): Promise<GetOrdersByUserRow[]> {
	const rows = await new Promise<unknown[]>((resolve, reject) => {
		conn.execute({ sqlText: `SELECT id, total, notes, created_at FROM orders WHERE user_id = ? ORDER BY created_at DESC`, binds: [user_id] as unknown as Binds, complete: (err, _stmt, rows) => {
			if (err) reject(err);
			else resolve((rows ?? []).map(normalizeRow));
		}});
	});
	return rows as GetOrdersByUserRow[];
}

/** Row type for GetOrderTotal queries. */
export interface GetOrderTotalRow {
	total_sum: number | null;
}

/** Fetch a single GetOrderTotalRow. */
export async function getOrderTotal(
	conn: Connection,
	user_id: number,
): Promise<GetOrderTotalRow> {
	const rows = await new Promise<unknown[]>((resolve, reject) => {
		conn.execute({ sqlText: `SELECT SUM(total) AS total_sum FROM orders WHERE user_id = ?`, binds: [user_id] as unknown as Binds, complete: (err, _stmt, rows) => {
			if (err) reject(err);
			else resolve((rows ?? []).map(normalizeRow));
		}});
	});
	if (rows.length === 0) {
		throw new Error("no row found for query: GetOrderTotal");
	}
	return rows[0] as GetOrderTotalRow;
}

/** Execute a query and return the number of affected rows. */
export async function deleteOrdersByUser(
	conn: Connection,
	user_id: number,
): Promise<number> {
	const count = await new Promise<number>((resolve, reject) => {
		conn.execute({ sqlText: `DELETE FROM orders WHERE id IN (SELECT id FROM orders WHERE user_id = ?)`, binds: [user_id] as unknown as Binds, complete: (err, stmt) => {
			if (err) reject(err);
			else resolve(stmt?.getNumUpdatedRows() ?? 0);
		}});
	});
	return count;
}

/** Row type for GetUserById queries. */
export interface GetUserByIdRow {
	id: number;
	name: string;
	email: string | null;
	active: boolean;
	metadata: Record<string, unknown> | null;
	created_at: string;
	updated_at: string | null;
}

/** Fetch a single GetUserByIdRow. */
export async function getUserById(
	conn: Connection,
	id: number,
): Promise<GetUserByIdRow> {
	const rows = await new Promise<unknown[]>((resolve, reject) => {
		conn.execute({ sqlText: `SELECT id, name, email, active, metadata, created_at, updated_at FROM users WHERE id = ?`, binds: [id] as unknown as Binds, complete: (err, _stmt, rows) => {
			if (err) reject(err);
			else resolve((rows ?? []).map(normalizeRow));
		}});
	});
	if (rows.length === 0) {
		throw new Error("no row found for query: GetUserById");
	}
	return rows[0] as GetUserByIdRow;
}

/** Row type for ListActiveUsers queries. */
export interface ListActiveUsersRow {
	id: number;
	name: string;
	email: string | null;
}

/** Fetch all ListActiveUsersRow rows. */
export async function listActiveUsers(
	conn: Connection,
): Promise<ListActiveUsersRow[]> {
	const rows = await new Promise<unknown[]>((resolve, reject) => {
		conn.execute({ sqlText: `SELECT id, name, email FROM users WHERE active = TRUE`, binds: [] as unknown as Binds, complete: (err, _stmt, rows) => {
			if (err) reject(err);
			else resolve((rows ?? []).map(normalizeRow));
		}});
	});
	return rows as ListActiveUsersRow[];
}

/** Execute a query returning no rows. */
export async function createUser(
	conn: Connection,
	name: string,
	email: string | null,
	active: boolean,
): Promise<void> {
	await new Promise<void>((resolve, reject) => {
		conn.execute({ sqlText: `INSERT INTO users (name, email, active) VALUES (?, ?, ?)`, binds: [name, email, active] as unknown as Binds, complete: (err) => err ? reject(err) : resolve() });
	});
}

/** Execute a query returning no rows. */
export async function updateUserEmail(
	conn: Connection,
	email: string | null,
	id: number,
): Promise<void> {
	await new Promise<void>((resolve, reject) => {
		conn.execute({ sqlText: `UPDATE users SET email = ?, updated_at = CURRENT_TIMESTAMP() WHERE id = ?`, binds: [email, id] as unknown as Binds, complete: (err) => err ? reject(err) : resolve() });
	});
}

/** Execute a query returning no rows. */
export async function deleteUser(conn: Connection, id: number): Promise<void> {
	await new Promise<void>((resolve, reject) => {
		conn.execute({ sqlText: `DELETE FROM users WHERE id = ?`, binds: [id] as unknown as Binds, complete: (err) => err ? reject(err) : resolve() });
	});
}

/** Row type for SearchUsers queries. */
export interface SearchUsersRow {
	id: number;
	name: string;
	email: string | null;
}

/** Fetch all SearchUsersRow rows. */
export async function searchUsers(
	conn: Connection,
	name: string,
): Promise<SearchUsersRow[]> {
	const rows = await new Promise<unknown[]>((resolve, reject) => {
		conn.execute({ sqlText: `SELECT id, name, email FROM users WHERE name LIKE ?`, binds: [name] as unknown as Binds, complete: (err, _stmt, rows) => {
			if (err) reject(err);
			else resolve((rows ?? []).map(normalizeRow));
		}});
	});
	return rows as SearchUsersRow[];
}
