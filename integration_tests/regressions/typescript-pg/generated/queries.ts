// scythe:provenance v=0.23.0 backend=typescript-pg engine=postgresql schema=sch3:171ba19773e3594a queries=q1:17ba7f6e3789a76e options=opt1:cbf29ce484222325
import type { PoolClient } from "pg";


/** Row type for CountItems queries. */
export interface CountItemsRow {
	n: string;
}

/** Fetch a single CountItemsRow. */
export async function countItems(
	client: Pick<PoolClient, "query">,
): Promise<CountItemsRow> {
	const { rows } = await client.query<CountItemsRow>(
		`SELECT COUNT(*) AS n FROM probe_items`,
	);
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: CountItems");
	}
	return row;
}

/** Row type for SumQty queries. */
export interface SumQtyRow {
	total: string | null;
}

/** Fetch a single SumQtyRow. */
export async function sumQty(
	client: Pick<PoolClient, "query">,
): Promise<SumQtyRow> {
	const { rows } = await client.query<SumQtyRow>(
		`SELECT SUM(qty) AS total FROM probe_items`,
	);
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: SumQty");
	}
	return row;
}

/** Row type for ItemRowNumbers queries. */
export interface ItemRowNumbersRow {
	n: string;
}

/** Fetch all ItemRowNumbersRow rows. */
export async function itemRowNumbers(
	client: Pick<PoolClient, "query">,
): Promise<ItemRowNumbersRow[]> {
	const { rows } = await client.query<ItemRowNumbersRow>(
		`SELECT row_number() OVER (ORDER BY id) AS n FROM probe_items`,
	);
	return rows;
}

/** Row type for CreatedDays queries. */
export interface CreatedDaysRow {
	day: Date;
}

/** Fetch all CreatedDaysRow rows. */
export async function createdDays(
	client: Pick<PoolClient, "query">,
): Promise<CreatedDaysRow[]> {
	const { rows } = await client.query<CreatedDaysRow>(
		`SELECT created_at::date AS day FROM probe_items`,
	);
	return rows;
}

/** Row type for IdsNotIn queries. */
export interface IdsNotInRow {
	id: string;
}

/** Fetch all IdsNotInRow rows. */
export async function idsNotIn(
	client: Pick<PoolClient, "query">,
	ids: ReadonlyArray<string>,
): Promise<IdsNotInRow[]> {
	const { rows } = await client.query<IdsNotInRow>(
		`SELECT id FROM probe_items WHERE id <> ALL($1::text[])`,
		[ids],
	);
	return rows;
}

/** Row type for ListThreads queries. */
export interface ListThreadsRow {
	createdAt: Date;
	ownerId: string;
}

/** Fetch all ListThreadsRow rows. */
export async function listThreads(
	client: Pick<PoolClient, "query">,
): Promise<ListThreadsRow[]> {
	const { rows } = await client.query<ListThreadsRow>(
		`SELECT "createdAt", "ownerId" FROM probe_threads`,
	);
	return rows;
}

/** Params for InsertItemRow batch operation. */
export interface InsertItemRowBatchParams {
	id: string;
	qty: number;
	label: string;
	doc: unknown;
}

/** Execute InsertItem for each item in the batch within the caller's transaction using a savepoint. */
export async function insertItemBatch(
	client: Pick<PoolClient, "query">,
	items: InsertItemRowBatchParams[],
): Promise<void> {
	try {
		await client.query("SAVEPOINT scythe_batch");
		for (const item of items) {
			await client.query(
				`INSERT INTO probe_items (id, qty, label, doc) VALUES ($1, $2, $3, $4)`,
				[item.id, item.qty, item.label, JSON.stringify(item.doc)],
			);
		}
		await client.query("RELEASE SAVEPOINT scythe_batch");
	} catch (error) {
		await client.query("ROLLBACK TO SAVEPOINT scythe_batch");
		throw error;
	}
}

/** Row type for FindByLabel queries. */
export interface FindByLabelRow {
	id: string;
}

/** Fetch all FindByLabelRow rows. */
export async function findByLabel(
	client: Pick<PoolClient, "query">,
	label: string | null,
): Promise<FindByLabelRow[]> {
	const { rows } = await client.query<FindByLabelRow>(
		`SELECT id FROM probe_items WHERE ($1::text IS NULL OR label = $1)`,
		[label],
	);
	return rows;
}

/** Execute a query returning no rows. */
export async function setDoc(
	client: Pick<PoolClient, "query">,
	doc: unknown,
	id: string,
): Promise<void> {
	await client.query(
		`UPDATE probe_items SET doc = $1 WHERE id = $2`,
		[JSON.stringify(doc), id],
	);
}

/** Row type for GetDoc queries. */
export interface GetDocRow {
	doc: unknown;
}

/** Fetch a single GetDocRow. */
export async function getDoc(
	client: Pick<PoolClient, "query">,
	id: string,
): Promise<GetDocRow> {
	const { rows } = await client.query<GetDocRow>(
		`SELECT doc FROM probe_items WHERE id = $1`,
		[id],
	);
	const row = rows[0];
	if (row === undefined) {
		throw new Error("no row found for query: GetDoc");
	}
	return row;
}

/** Row type for UnnestTags queries. */
export interface UnnestTagsRow {
	x: string | null;
}

/** Fetch all UnnestTagsRow rows. */
export async function unnestTags(
	client: Pick<PoolClient, "query">,
	p1: ReadonlyArray<string>,
): Promise<UnnestTagsRow[]> {
	const { rows } = await client.query<UnnestTagsRow>(
		`SELECT t.x FROM unnest($1::text[]) AS t(x)`,
		[p1],
	);
	return rows;
}

/** Row type for RankItems queries. */
export interface RankItemsRow {
	rank: number | null;
}

/** Fetch all RankItemsRow rows. */
export async function rankItems(
	client: Pick<PoolClient, "query">,
	p1: string,
): Promise<RankItemsRow[]> {
	const { rows } = await client.query<RankItemsRow>(
		`SELECT ts_rank(to_tsvector('english', label), plainto_tsquery('english', $1)) AS rank FROM probe_items`,
		[p1],
	);
	return rows;
}

/** Row type for ExpandJson queries. */
export interface ExpandJsonRow {
	element: unknown | null;
}

/** Fetch all ExpandJsonRow rows. */
export async function expandJson(
	client: Pick<PoolClient, "query">,
): Promise<ExpandJsonRow[]> {
	const { rows } = await client.query<ExpandJsonRow>(
		`SELECT jsonb_path_query(doc, '$[*]') AS element FROM probe_items`,
	);
	return rows;
}

/** Row type for SplitTags queries. */
export interface SplitTagsRow {
	parts: Array<string>;
}

/** Fetch all SplitTagsRow rows. */
export async function splitTags(
	client: Pick<PoolClient, "query">,
): Promise<SplitTagsRow[]> {
	const { rows } = await client.query<SplitTagsRow>(
		`SELECT string_to_array('a,b', ',') AS parts`,
	);
	return rows;
}

/** Row type for SeriesSelect queries. */
export interface SeriesSelectRow {
	n: number;
}

/** Fetch all SeriesSelectRow rows. */
export async function seriesSelect(
	client: Pick<PoolClient, "query">,
): Promise<SeriesSelectRow[]> {
	const { rows } = await client.query<SeriesSelectRow>(
		`SELECT generate_series(1, 3) AS n`,
	);
	return rows;
}
