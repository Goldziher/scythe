//! Plans that leave ignored objects alone.

use scythe_inspect::plan::Plan;
use scythe_inspect::{CompareOptions, IgnoreObjects};

use super::apply::converge;
use super::{compare, defaults, everything, suite, summary};

fn ignoring(globs: &[&str]) -> CompareOptions {
    CompareOptions {
        ignore_objects: IgnoreObjects::new(globs).expect("globs"),
        ..defaults()
    }
}

#[tokio::test]
async fn should_leave_ignored_objects_that_only_the_database_has() {
    const DECLARED: &str =
        "CREATE TABLE events (at date NOT NULL, id integer, kind varchar(8)) PARTITION BY RANGE (at);";
    // Created at run time, as a partition job or a queue library would.
    const RUNTIME: &str = "
CREATE TABLE events_2020 PARTITION OF events FOR VALUES FROM ('2020-01-01') TO ('2021-01-01');
ALTER TABLE events_2020 ENABLE ROW LEVEL SECURITY;
CREATE POLICY own ON events_2020 USING (id = 1);
CREATE TABLE queue_jobs (id serial PRIMARY KEY, state text CHECK (state <> ''));
CREATE INDEX queue_state ON queue_jobs (state);
CREATE FUNCTION queue_size() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM queue_jobs';
CREATE VIEW queue_open AS SELECT id FROM queue_jobs;
";
    let ignoring = CompareOptions {
        ignore_objects: IgnoreObjects::new(&["public.events_20*", "queue_*"]).expect("globs"),
        ..everything()
    };
    let suite = suite().await;
    let (target, client) = suite.target("plan_apply_ignore", &format!("{DECLARED}{RUNTIME}")).await;

    let same = compare(&target, DECLARED, &ignoring).await.expect("compare");
    let added = format!("{DECLARED} ALTER TABLE events ADD COLUMN note text;");
    converge(&target, &client, &added, &ignoring).await;
    // The policy of the partition uses the column, and would not come back.
    let retyped = added.replace("id integer", "id bigint");
    let comparison = compare(&target, &retyped, &ignoring).await.expect("compare");
    let refused = Plan::new(&comparison, &ignoring);
    let kept: i64 = client
        .query_one("SELECT count(*) FROM pg_policy WHERE polname = 'own'", &[])
        .await
        .expect("count policies")
        .get(0);

    suite.drop("plan_apply_ignore", client).await;
    assert_eq!(summary(&same.diff), Vec::<String>::new());
    assert_eq!(refused.steps, [], "{refused}");
    assert_eq!(refused.unsupported[0].name, "events_2020.own", "{refused}");
    assert_eq!(kept, 1);
}

#[tokio::test]
async fn should_not_plan_a_drop_that_takes_an_ignored_object_with_it() {
    let cases = [
        // A partition goes with its parent, rows and all.
        (
            "CREATE TABLE p (k int) PARTITION BY LIST (k); CREATE TABLE p_rt PARTITION OF p FOR VALUES IN (1);",
            "SELECT 1;",
            "p_rt",
        ),
        // An index goes with its column.
        (
            "CREATE TABLE t (a int, b int); CREATE INDEX tmp_i ON t (b);",
            "CREATE TABLE t (a int);",
            "tmp_i",
        ),
        (
            "CREATE TABLE t (a int); CREATE VIEW tmp_v AS SELECT a FROM t;",
            "SELECT 1;",
            "tmp_v",
        ),
    ];
    let suite = suite().await;
    let mut plans = Vec::new();
    for (live, desired, _) in cases {
        let (target, client) = suite.target("plan_apply_ignored_drop", live).await;
        let options = ignoring(&["p_rt", "tmp_*"]);
        let comparison = compare(&target, desired, &options).await.expect("compare");
        plans.push(Plan::new(&comparison, &options));
        suite.drop("plan_apply_ignored_drop", client).await;
    }

    for (plan, (_, _, ignored)) in plans.iter().zip(cases) {
        assert_eq!(plan.steps, [], "{plan}");
        assert_eq!(plan.unsupported[0].name, ignored, "{plan}");
    }
}

#[tokio::test]
async fn should_compare_a_declared_index_of_a_view_whose_name_is_ignored() {
    const VIEW: &str = "CREATE MATERIALIZED VIEW mv_a AS SELECT 1 AS x, 2 AS y;";
    let live = format!("{VIEW} CREATE INDEX i ON mv_a (x);");
    let desired = format!("{VIEW} CREATE UNIQUE INDEX i ON mv_a (y);");
    let suite = suite().await;
    let (target, client) = suite.target("plan_apply_ignored_index", &live).await;

    let comparison = compare(&target, &desired, &ignoring(&["mv_*"])).await.expect("compare");

    suite.drop("plan_apply_ignored_index", client).await;
    assert_eq!(summary(&comparison.diff), ["Replace Index i"]);
}

#[tokio::test]
async fn should_keep_what_an_ignored_partition_has_of_its_own_when_its_parent_changes() {
    const SETTINGS: &str = "
SELECT string_agg(concat_ws(' ', c.relname, pg_get_expr(d.adbin, d.adrelid), a.attstattarget), '; '
                  ORDER BY c.relname)
FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = 'v'
LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
WHERE c.relname LIKE 'p\\_%' AND c.relkind IN ('r', 'p')";
    const PARTITIONS: &str = "
CREATE TABLE p_a PARTITION OF p FOR VALUES IN (2);
ALTER TABLE p_a ALTER COLUMN v SET DEFAULT 'a';";
    // Created at run time: one with a default of its own, one below it.
    const RUNTIME: &str = "
CREATE TABLE p_rt PARTITION OF p FOR VALUES IN (1) PARTITION BY LIST (k);
ALTER TABLE p_rt ALTER COLUMN v SET DEFAULT 'own';
ALTER TABLE p_rt ALTER COLUMN v SET STATISTICS 7;
CREATE TABLE p_rt_1 PARTITION OF p_rt FOR VALUES IN (1);
ALTER TABLE p_rt_1 ALTER COLUMN v SET DEFAULT 'deeper';";
    const TENANT: &str = "CREATE FUNCTION tenant() RETURNS text LANGUAGE sql AS 'SELECT ''t''';";
    let parent = |v: &str| format!("CREATE TABLE p (k int, v {v}) PARTITION BY LIST (k);");
    let other = "CREATE FUNCTION tenant(a int DEFAULT 0) RETURNS text LANGUAGE sql AS 'SELECT ''u''';";
    let cases = [
        (parent("text DEFAULT 'x'"), parent("text DEFAULT 'z'")),
        (parent("text DEFAULT 'x' NOT NULL"), parent("text")),
        (parent("text"), parent("text DEFAULT 'z'")),
        // The parent's default is cleared and set again around the function.
        (
            format!("{TENANT} {}", parent("text DEFAULT tenant()")),
            format!("{other} {}", parent("text DEFAULT tenant()")),
        ),
    ];
    let suite = suite().await;
    let mut kept = Vec::new();
    for (old, new) in &cases {
        let live = format!("{old} {PARTITIONS} {RUNTIME}");
        let (target, client) = suite.target("plan_apply_partition_own", &live).await;
        let before: String = client.query_one(SETTINGS, &[]).await.expect("settings").get(0);
        converge(&target, &client, &format!("{new} {PARTITIONS}"), &ignoring(&["p_rt*"])).await;
        let after: String = client.query_one(SETTINGS, &[]).await.expect("settings").get(0);
        suite.drop("plan_apply_partition_own", client).await;
        kept.push((before, after));
    }

    for (before, after) in kept {
        // Every row but that of the declared partition.
        let ignored = |settings: &str| settings.split("; ").skip(1).map(str::to_string).collect::<Vec<_>>();
        assert_eq!(ignored(&after), ignored(&before));
    }
}

#[tokio::test]
async fn should_not_plan_any_drop_that_an_ignored_object_needs_to_stay() {
    const PARTITIONED: &str = "CREATE TABLE p (k int, a int, b int) PARTITION BY LIST (k);";
    let fewer = "CREATE TABLE p (k int, a int) PARTITION BY LIST (k);";
    let partition = "CREATE TABLE p_rt PARTITION OF p FOR VALUES IN (1);";
    let cases = [
        // The index of an ignored partition goes with its parent's column.
        (
            format!("{PARTITIONED} {partition} CREATE INDEX tmp_i ON p_rt (b);"),
            fewer.to_string(),
            "tmp_i",
        ),
        (
            format!("{PARTITIONED} {partition} CREATE POLICY own ON p_rt USING (b = 1);"),
            fewer.to_string(),
            "p_rt.own",
        ),
        (
            "CREATE TYPE mood AS ENUM ('ok'); CREATE TABLE tmp_t (m mood);".to_string(),
            "SELECT 1;".to_string(),
            "tmp_t",
        ),
        (
            "CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
             CREATE TABLE tmp_t (a int);
             CREATE TRIGGER touched BEFORE INSERT ON tmp_t FOR EACH ROW EXECUTE FUNCTION touch();"
                .to_string(),
            "SELECT 1;".to_string(),
            "tmp_t.touched",
        ),
        (
            "CREATE SEQUENCE ids; CREATE TABLE tmp_t (a bigint DEFAULT nextval('ids'));".to_string(),
            "SELECT 1;".to_string(),
            "tmp_t.a",
        ),
        (
            "CREATE EXTENSION citext; CREATE TABLE tmp_t (a citext);".to_string(),
            "SELECT 1;".to_string(),
            "tmp_t",
        ),
        (
            "CREATE TABLE t (a int, b int); CREATE VIEW tmp_v AS SELECT b FROM t;".to_string(),
            "CREATE TABLE t (a int);".to_string(),
            "tmp_v",
        ),
    ];
    let suite = suite().await;
    let mut plans = Vec::new();
    for (live, desired, _) in &cases {
        let (target, client) = suite.target("plan_apply_ignored_needs", live).await;
        let options = ignoring(&["p_rt", "tmp_*"]);
        let comparison = compare(&target, desired, &options).await.expect("compare");
        plans.push(Plan::new(&comparison, &options));
        suite.drop("plan_apply_ignored_needs", client).await;
    }

    for (plan, (_, _, ignored)) in plans.iter().zip(&cases) {
        assert_eq!(plan.steps, [], "{plan}");
        let named: Vec<&str> = plan.unsupported.iter().map(|object| object.name.as_str()).collect();
        assert!(named.contains(ignored), "{ignored}: {plan}");
    }
}

#[tokio::test]
async fn should_keep_the_schema_of_ignored_objects() {
    const RUNTIME: &str = "
CREATE SCHEMA queue;
COMMENT ON SCHEMA queue IS 'made by a library';
CREATE TYPE queue.state AS ENUM ('new');
CREATE TABLE queue.jobs (id serial PRIMARY KEY, state queue.state);
CREATE INDEX jobs_state ON queue.jobs (state);
CREATE FUNCTION queue.size() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM queue.jobs';";
    let options = ignoring(&["public.events_20*", "queue.*"]);
    let suite = suite().await;
    let (target, client) = suite.target("plan_apply_ignored_schema", RUNTIME).await;

    let same = compare(&target, "SELECT 1;", &options).await.expect("compare");
    converge(&target, &client, "CREATE TABLE t (a int);", &options).await;

    suite.drop("plan_apply_ignored_schema", client).await;
    assert_eq!(summary(&same.diff), Vec::<String>::new());
}

#[tokio::test]
async fn should_let_a_parent_take_back_what_an_ignored_partition_only_inherited() {
    const RUNTIME: &str = "CREATE TABLE p_rt PARTITION OF p FOR VALUES IN (1);";
    let parent = |v: &str| format!("CREATE TABLE p (k int{v}) PARTITION BY LIST (k);");
    let function = "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1';";
    let sequence = "CREATE SEQUENCE s;";
    let mood = "CREATE TYPE mood AS ENUM ('ok');";
    let cases = [
        (parent(", v serial"), parent("")),
        (
            format!("{sequence} {}", parent(", v bigint DEFAULT nextval('s')")),
            parent(", v bigint"),
        ),
        (
            format!("{sequence} {}", parent(", v bigint DEFAULT nextval('s')")),
            parent(""),
        ),
        (format!("{function} {}", parent(", v int DEFAULT f()")), parent("")),
        (
            format!("{function} {}", parent(", v int DEFAULT f()")),
            parent(", v int DEFAULT 2"),
        ),
        (format!("{mood} {}", parent(", v mood DEFAULT 'ok'")), parent("")),
    ];
    let suite = suite().await;
    for (old, new) in &cases {
        let live = format!("{old} {RUNTIME}");
        let (target, client) = suite.target("plan_apply_partition_inherits", &live).await;
        converge(&target, &client, new, &ignoring(&["p_rt"])).await;
        suite.drop("plan_apply_partition_inherits", client).await;
    }
}

#[tokio::test]
async fn should_keep_the_storage_and_compression_of_an_ignored_partition_over_a_retype() {
    const SETTINGS: &str = "SELECT attstorage::text || coalesce(to_jsonb(a) ->> 'attcompression', '') \
                            FROM pg_attribute a WHERE attrelid = 'p_rt'::regclass AND attname = 'v'";
    let parent = |v: &str| format!("CREATE TABLE p (k int, v {v}) PARTITION BY LIST (k);");
    let live = format!(
        "{} CREATE TABLE p_rt PARTITION OF p FOR VALUES IN (1);
         ALTER TABLE p_rt ALTER COLUMN v SET STORAGE EXTERNAL;",
        parent("varchar(8)")
    );
    let suite = suite().await;
    let (target, client) = suite.target("plan_apply_partition_storage", &live).await;
    // Column compression is new in PostgreSQL 14.
    let version: i32 = client
        .query_one("SELECT current_setting('server_version_num')::int4", &[])
        .await
        .expect("version")
        .get(0);
    let compressed = version >= 140_000;
    if compressed {
        client
            .batch_execute("ALTER TABLE p_rt ALTER COLUMN v SET COMPRESSION pglz")
            .await
            .expect("test setup: compression");
    }

    converge(&target, &client, &parent("text"), &ignoring(&["p_rt"])).await;
    let after: String = client.query_one(SETTINGS, &[]).await.expect("settings").get(0);

    suite.drop("plan_apply_partition_storage", client).await;
    assert_eq!(after, if compressed { "ep" } else { "e" });
}

#[tokio::test]
async fn should_drop_a_column_an_ignored_object_only_shares_the_name_of() {
    let live = "CREATE TABLE m (id int PRIMARY KEY, k int, j int);
                CREATE TABLE tmp_refs (k int REFERENCES m (id), j int);
                CREATE INDEX tmp_j ON tmp_refs (j);
                CREATE VIEW tmp_v AS SELECT id AS k, 0 AS j FROM m;";
    let suite = suite().await;
    let (target, client) = suite.target("plan_apply_shared_name", live).await;

    let desired = "CREATE TABLE m (id int PRIMARY KEY);";
    converge(&target, &client, desired, &ignoring(&["tmp_*"])).await;

    suite.drop("plan_apply_shared_name", client).await;
}

#[tokio::test]
async fn should_rebind_the_callers_of_a_function_a_dropped_domain_checks_with() {
    const OLD: &str = "CREATE FUNCTION valid(a int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT a > 0';";
    const NEW: &str =
        "CREATE FUNCTION valid(a int, b int DEFAULT 0) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT a > b';";
    const DOMAIN: &str = "CREATE DOMAIN d AS int DEFAULT 1 CHECK (valid(VALUE));";
    const VIEW: &str = "CREATE VIEW v AS SELECT valid(1) AS ok;";
    let live = format!("{OLD} {DOMAIN} CREATE TABLE t (a d); {VIEW}");
    let suite = suite().await;

    let (target, client) = suite.target("plan_apply_domain_callers", &live).await;
    converge(
        &target,
        &client,
        &format!("{NEW} CREATE TABLE t (a int); {VIEW}"),
        &defaults(),
    )
    .await;
    suite.drop("plan_apply_domain_callers", client).await;

    // The domain stays on the column, and cannot be rebuilt under it.
    let (target, client) = suite.target("plan_apply_domain_kept", &live).await;
    let desired = format!("{NEW} {DOMAIN} CREATE TABLE t (a d); {VIEW}");
    let comparison = compare(&target, &desired, &defaults()).await.expect("compare");
    let plan = Plan::new(&comparison, &defaults());
    suite.drop("plan_apply_domain_kept", client).await;
    assert_eq!(plan.steps, [], "{plan}");
    assert_eq!(plan.unsupported.len(), 1, "{plan}");
    assert_eq!(plan.unsupported[0].name, "d", "{plan}");
}

#[tokio::test]
async fn should_alter_a_kept_domain_that_stops_calling_a_dropped_function() {
    const TEXT: &str = "CREATE FUNCTION valid(a text) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT true';";
    const INT: &str = "CREATE FUNCTION valid(a int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT a > 0';";
    let cases = [
        ("CHECK (valid(VALUE))", "CHECK (VALUE > 0)"),
        (
            "DEFAULT CASE WHEN valid(1) THEN 1 END CHECK (VALUE > 0)",
            "DEFAULT 2 CHECK (VALUE > 0)",
        ),
        ("CONSTRAINT c CHECK (valid(VALUE))", "CONSTRAINT c CHECK (VALUE > 0)"),
    ];
    let suite = suite().await;
    for (old, new) in cases {
        let live = format!("{TEXT} {INT} CREATE DOMAIN d AS int {old}; CREATE TABLE t (a d);");
        let (target, client) = suite.target("plan_apply_domain_altered", &live).await;
        let desired = format!("{TEXT} CREATE DOMAIN d AS int {new}; CREATE TABLE t (a d);");
        converge(&target, &client, &desired, &defaults()).await;
        suite.drop("plan_apply_domain_altered", client).await;
    }
}

#[tokio::test]
async fn should_drop_a_generated_column_and_its_base_over_an_ignored_partition() {
    let live = "CREATE TABLE p (k int, a int, g int GENERATED ALWAYS AS (a * 2) STORED) PARTITION BY LIST (k);
                CREATE TABLE p_rt PARTITION OF p FOR VALUES IN (1);";
    let suite = suite().await;
    let (target, client) = suite.target("plan_apply_generated_partition", live).await;

    let desired = "CREATE TABLE p (k int) PARTITION BY LIST (k);";
    converge(&target, &client, desired, &ignoring(&["p_rt"])).await;

    suite.drop("plan_apply_generated_partition", client).await;
}
