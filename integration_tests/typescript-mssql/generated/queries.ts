// scythe:provenance v=0.21.1 backend=typescript-mssql engine=mssql schema=sch3:f761f948742217a4 queries=q1:e28b6d666ef6b1da options=opt1:cbf29ce484222325
import sql from "mssql";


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
	pool: sql.ConnectionPool,
	id: number,
	user_id: number,
	total: string,
	notes: string | null,
): Promise<CreateOrderRow> {
	const request = pool.request();
	request.input("p1", sql.Int, id);
	request.input("p2", sql.Int, user_id);
	request.input("p3", sql.VarChar, total);
	request.input("p4", sql.NVarChar, notes);
	const result = await request.query<CreateOrderRow>(`INSERT INTO orders (id, user_id, total, notes)
OUTPUT INSERTED.id, INSERTED.user_id, INSERTED.total, INSERTED.notes, INSERTED.created_at
VALUES (@p1, @p2, @p3, @p4)`);
	const row = result.recordset[0];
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
	pool: sql.ConnectionPool,
	user_id: number,
): Promise<GetOrdersByUserRow[]> {
	const request = pool.request();
	request.input("p1", sql.Int, user_id);
	const result = await request.query<GetOrdersByUserRow>(`SELECT id, total, notes, created_at FROM orders WHERE user_id = @p1 ORDER BY created_at DESC`);
	return result.recordset;
}

/** Row type for GetOrderTotal queries. */
export interface GetOrderTotalRow {
	total_sum: string | null;
}

/** Fetch a single GetOrderTotalRow. */
export async function getOrderTotal(
	pool: sql.ConnectionPool,
	user_id: number,
): Promise<GetOrderTotalRow> {
	const request = pool.request();
	request.input("p1", sql.Int, user_id);
	const result = await request.query<GetOrderTotalRow>(`SELECT SUM(total) AS total_sum FROM orders WHERE user_id = @p1`);
	const row = result.recordset[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetOrderTotal");
	}
	return row;
}

/** Execute a query and return the number of affected rows. */
export async function deleteOrdersByUser(
	pool: sql.ConnectionPool,
	user_id: number,
): Promise<number> {
	const request = pool.request();
	request.input("p1", sql.Int, user_id);
	const result = await request.query(`DELETE FROM orders WHERE user_id = @p1`);
	return result.rowsAffected[0] ?? 0;
}

/** Row type for GetUserById queries. */
export interface GetUserByIdRow {
	id: number;
	name: string;
	email: string | null;
	active: boolean;
	created_at: Date;
}

/** Fetch a single GetUserByIdRow. */
export async function getUserById(
	pool: sql.ConnectionPool,
	id: number,
): Promise<GetUserByIdRow> {
	const request = pool.request();
	request.input("p1", sql.Int, id);
	const result = await request.query<GetUserByIdRow>(`SELECT id, name, email, active, created_at FROM users WHERE id = @p1`);
	const row = result.recordset[0];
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
	pool: sql.ConnectionPool,
): Promise<ListActiveUsersRow[]> {
	const request = pool.request();
	const result = await request.query<ListActiveUsersRow>(`SELECT id, name, email FROM users WHERE active = CAST(1 AS BIT)`);
	return result.recordset;
}

/** Row type for CreateUser queries. */
export interface CreateUserRow {
	id: number;
	name: string;
	email: string | null;
	active: boolean;
	created_at: Date;
}

/** Fetch a single CreateUserRow. */
export async function createUser(
	pool: sql.ConnectionPool,
	id: number,
	name: string,
	email: string | null,
	active: boolean,
): Promise<CreateUserRow> {
	const request = pool.request();
	request.input("p1", sql.Int, id);
	request.input("p2", sql.NVarChar, name);
	request.input("p3", sql.NVarChar, email);
	request.input("p4", sql.Bit, active);
	const result = await request.query<CreateUserRow>(`INSERT INTO users (id, name, email, active)
OUTPUT INSERTED.id, INSERTED.name, INSERTED.email, INSERTED.active, INSERTED.created_at
VALUES (@p1, @p2, @p3, @p4)`);
	const row = result.recordset[0];
	if (row === undefined) {
		throw new Error("no row found for query: CreateUser");
	}
	return row;
}

/** Execute a query returning no rows. */
export async function updateUserEmail(
	pool: sql.ConnectionPool,
	email: string | null,
	id: number,
): Promise<void> {
	const request = pool.request();
	request.input("p1", sql.NVarChar, email);
	request.input("p2", sql.Int, id);
	await request.query(`UPDATE users SET email = @p1 WHERE id = @p2`);
}

/** Execute a query returning no rows. */
export async function deleteUser(
	pool: sql.ConnectionPool,
	id: number,
): Promise<void> {
	const request = pool.request();
	request.input("p1", sql.Int, id);
	await request.query(`DELETE FROM users WHERE id = @p1`);
}

/** Row type for SearchUsers queries. */
export interface SearchUsersRow {
	id: number;
	name: string;
	email: string | null;
}

/** Fetch all SearchUsersRow rows. */
export async function searchUsers(
	pool: sql.ConnectionPool,
	name: string,
): Promise<SearchUsersRow[]> {
	const request = pool.request();
	request.input("p1", sql.NVarChar, name);
	const result = await request.query<SearchUsersRow>(`SELECT id, name, email FROM users WHERE name LIKE @p1`);
	return result.recordset;
}
