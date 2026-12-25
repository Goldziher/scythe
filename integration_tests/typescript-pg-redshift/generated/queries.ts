// scythe:provenance v=0.23.0 backend=typescript-pg engine=redshift schema=sch3:a4457eae974a6707 queries=q1:1d594d539783fc08 options=opt1:cbf29ce484222325
import type { PoolClient } from "pg";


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
	client: Pick<PoolClient, "query">,
	user_id: number,
	total: string,
	notes: string | null,
): Promise<CreateOrderRow> {
	const { rows } = await client.query<CreateOrderRow>(
		`INSERT INTO orders (user_id, total, notes)
VALUES ($1, $2, $3)
RETURNING id, user_id, total, notes, created_at`,
		[user_id, total, notes],
	);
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
	client: Pick<PoolClient, "query">,
	user_id: number,
): Promise<GetOrdersByUserRow[]> {
	const { rows } = await client.query<GetOrdersByUserRow>(
		`SELECT id, total, notes, created_at FROM orders WHERE user_id = $1 ORDER BY created_at DESC`,
		[user_id],
	);
	return rows;
}

/** Row type for GetOrderTotal queries. */
export interface GetOrderTotalRow {
	total_sum: string | null;
}

/** Fetch a single GetOrderTotalRow. */
export async function getOrderTotal(
	client: Pick<PoolClient, "query">,
	user_id: number,
): Promise<GetOrderTotalRow> {
	const { rows } = await client.query<GetOrderTotalRow>(
		`SELECT SUM(total) AS total_sum FROM orders WHERE user_id = $1`,
		[user_id],
	);
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetOrderTotal");
	}
	return row;
}

/** Execute a query and return the number of affected rows. */
export async function deleteOrdersByUser(
	client: Pick<PoolClient, "query">,
	user_id: number,
): Promise<number> {
	const result = await client.query(
		`DELETE FROM orders WHERE user_id = $1`,
		[user_id],
	);
	return result.rowCount ?? 0;
}

/** Row type for GetUserById queries. */
export interface GetUserByIdRow {
	id: number;
	name: string;
	email: string | null;
	status: string;
	created_at: Date;
}

/** Fetch a single GetUserByIdRow. */
export async function getUserById(
	client: Pick<PoolClient, "query">,
	id: number,
): Promise<GetUserByIdRow> {
	const { rows } = await client.query<GetUserByIdRow>(
		`SELECT id, name, email, status, created_at
FROM users
WHERE id = $1`,
		[id],
	);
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
	client: Pick<PoolClient, "query">,
	status: string,
): Promise<ListActiveUsersRow[]> {
	const { rows } = await client.query<ListActiveUsersRow>(
		`SELECT id, name, email
FROM users
WHERE status = $1`,
		[status],
	);
	return rows;
}

/** Row type for CreateUser queries. */
export interface CreateUserRow {
	id: number;
	name: string;
	email: string | null;
	status: string;
	created_at: Date;
}

/** Fetch a single CreateUserRow. */
export async function createUser(
	client: Pick<PoolClient, "query">,
	name: string,
	email: string | null,
	status: string,
): Promise<CreateUserRow> {
	const { rows } = await client.query<CreateUserRow>(
		`INSERT INTO users (name, email, status)
VALUES ($1, $2, $3)
RETURNING id, name, email, status, created_at`,
		[name, email, status],
	);
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: CreateUser");
	}
	return row;
}

/** Execute a query returning no rows. */
export async function updateUserEmail(
	client: Pick<PoolClient, "query">,
	email: string | null,
	id: number,
): Promise<void> {
	await client.query(
		`UPDATE users SET email = $1 WHERE id = $2`,
		[email, id],
	);
}

/** Execute a query returning no rows. */
export async function deleteUser(
	client: Pick<PoolClient, "query">,
	id: number,
): Promise<void> {
	await client.query(`DELETE FROM users WHERE id = $1`, [id]);
}

/** Row type for SearchUsers queries. */
export interface SearchUsersRow {
	id: number;
	name: string;
	email: string | null;
}

/** Fetch all SearchUsersRow rows. */
export async function searchUsers(
	client: Pick<PoolClient, "query">,
	status: string,
): Promise<SearchUsersRow[]> {
	const { rows } = await client.query<SearchUsersRow>(
		`SELECT id, name, email
FROM users
WHERE status = $1
ORDER BY name`,
		[status],
	);
	return rows;
}
