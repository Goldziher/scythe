import pg from "pg";
import {
	countItems,
	sumQty,
	itemRowNumbers,
	createdDays,
	idsNotIn,
	listThreads,
	insertItemBatch,
	findByLabel,
	setDoc,
	getDoc,
	unnestTags,
	rankItems,
	expandJson,
	splitTags,
	seriesSelect,
} from "./generated/queries.js";

const DATABASE_URL =
	process.env["DATABASE_URL"] ?? "postgres://scythe:scythe@localhost:5432/scythe_test";

const pool = new pg.Pool({ connectionString: DATABASE_URL });

let exitCode = 0;
const failedTests = new Set<string>();

function assert(condition: boolean, testName: string, detail: string): void {
	if (!condition) {
		console.error(`FAIL: ${testName}: ${detail}`);
		exitCode = 1;
		failedTests.add(testName);
	}
}

function pass(testName: string): void {
	if (!failedTests.has(testName)) {
		console.log(`PASS: ${testName}`);
	}
}

async function main(): Promise<void> {
	const client = await pool.connect();
	try {
		await client.query("DROP TABLE IF EXISTS probe_items; DROP TABLE IF EXISTS probe_threads;");
		await client.query(
			`CREATE TABLE probe_items (
				id TEXT PRIMARY KEY,
				qty INT NOT NULL,
				label TEXT NOT NULL,
				tags TEXT[] NOT NULL DEFAULT '{}',
				doc JSONB NOT NULL DEFAULT '{}',
				due_on DATE,
				created_at TIMESTAMPTZ NOT NULL DEFAULT now()
			);
			CREATE TABLE probe_threads (
				"createdAt" TIMESTAMPTZ NOT NULL DEFAULT now(),
				"ownerId" TEXT NOT NULL
			);`,
		);

		await client.query(`INSERT INTO probe_threads ("ownerId") VALUES ('alice')`);
		const threads = await listThreads(client);
		const thread = threads[0];
		assert(thread !== undefined, "QuotedColumns", "expected one thread row");
		assert(thread?.createdAt instanceof Date, "QuotedColumns", "createdAt must be a Date");
		assert(typeof thread?.ownerId === "string", "QuotedColumns", "ownerId must be a string");
		assert(
			(thread as unknown as Record<string, unknown> | undefined)?.["created_at"] === undefined,
			"QuotedColumns",
			"the snake_case key must not appear at runtime",
		);
		pass("QuotedColumns");

		await client.query(
			`INSERT INTO probe_items (id, qty, label, doc) VALUES
				('a', 2, 'one', '{"k":1}'),
				('b', 3, 'two', '[1,2]')`,
		);

		const count = await countItems(client);
		assert(count.n === "2", "BigintCount", `expected "2", got ${JSON.stringify(count.n)}`);
		pass("BigintCount");

		const sum = await sumQty(client);
		assert(sum.total === "5", "BigintSum", `expected "5", got ${JSON.stringify(sum.total)}`);
		pass("BigintSum");

		const rowNumbers = await itemRowNumbers(client);
		assert(
			JSON.stringify(rowNumbers.map((row) => row.n)) === JSON.stringify(["1", "2"]),
			"BigintRowNumber",
			`expected string row numbers, got ${JSON.stringify(rowNumbers)}`,
		);
		pass("BigintRowNumber");

		const days = await createdDays(client);
		assert(days.length === 2, "DateCast", "expected two rows");
		assert(days.every((row) => row.day instanceof Date), "DateCast", "a cast date must be a Date");
		pass("DateCast");

		const notIn = await idsNotIn(client, ["a"]);
		assert(
			notIn.length === 1 && notIn[0]?.id === "b",
			"AllParameter",
			`expected only 'b', got ${JSON.stringify(notIn)}`,
		);
		pass("AllParameter");

		const byLabel = await findByLabel(client, "two");
		assert(byLabel.length === 1 && byLabel[0]?.id === "b", "OptionalCast", "value filter must apply");
		const allRows = await findByLabel(client, null);
		assert(allRows.length === 2, "OptionalCast", "NULL must skip the filter");
		pass("OptionalCast");

		await setDoc(client, [1, 2], "a");
		const doc = await getDoc(client, "a");
		assert(
			JSON.stringify(doc.doc) === JSON.stringify([1, 2]),
			"JsonArrayBinding",
			`expected a JSON array round-trip, got ${JSON.stringify(doc.doc)}`,
		);
		pass("JsonArrayBinding");

		const unnested = await unnestTags(client, ["x", "y"]);
		assert(
			JSON.stringify(unnested.map((row) => row.x)) === JSON.stringify(["x", "y"]),
			"UnnestColumns",
			`got ${JSON.stringify(unnested)}`,
		);
		pass("UnnestColumns");

		const ranked = await rankItems(client, "one");
		assert(typeof ranked[0]?.rank === "number", "FullTextSearch", `got ${JSON.stringify(ranked)}`);
		pass("FullTextSearch");

		const expanded = await expandJson(client);
		assert(expanded.length >= 2, "JsonPath", `expected path elements, got ${JSON.stringify(expanded)}`);
		pass("JsonPath");

		const parts = await splitTags(client);
		assert(
			JSON.stringify(parts[0]?.parts) === JSON.stringify(["a", "b"]),
			"StringToArray",
			`got ${JSON.stringify(parts)}`,
		);
		assert(typeof parts[0]?.parts[0] === "string", "StringToArray", "elements must be strings");
		pass("StringToArray");

		const series = await seriesSelect(client);
		assert(
			JSON.stringify(series.map((row) => row.n)) === JSON.stringify([1, 2, 3]),
			"GenerateSeriesSelect",
			`got ${JSON.stringify(series)}`,
		);
		pass("GenerateSeriesSelect");

		// #297: the batch must run inside the caller's transaction and never commit it.
		const before = await countItems(client);
		await client.query("BEGIN");
		try {
			await insertItemBatch(client, [{ id: "c", qty: 1, label: "three", doc: {} }]);
			const during = await countItems(client);
			assert(during.n === "3", "BatchSavepoint", "the batch row must be visible inside the transaction");
			await client.query("ROLLBACK");
		} catch (error) {
			await client.query("ROLLBACK");
			throw error;
		}
		const after = await countItems(client);
		assert(after.n === before.n, "BatchSavepoint", "the caller's ROLLBACK must discard the batch rows");
		pass("BatchSavepoint");

		// #303: a Pool (not just a PoolClient) is accepted.
		const pooled = await countItems(pool);
		assert(pooled.n === "2", "PoolHandle", `expected "2", got ${JSON.stringify(pooled.n)}`);
		pass("PoolHandle");
	} finally {
		client.release();
		await pool.end();
	}

	process.exit(exitCode);
}

main().catch((error) => {
	console.error(error);
	process.exit(1);
});
