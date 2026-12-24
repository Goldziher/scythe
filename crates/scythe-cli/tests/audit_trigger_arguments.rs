//! `scythe audit` reads a trigger whose function takes arguments (#434), also
//! when the schema is loaded from a config.

use std::process::Command;

const SCHEMA: &str = "CREATE TABLE gadgets (id uuid PRIMARY KEY, label text NOT NULL);
CREATE FUNCTION note_change() RETURNS trigger LANGUAGE plpgsql SET search_path = pg_catalog AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER t BEFORE UPDATE ON gadgets FOR EACH ROW EXECUTE FUNCTION note_change('changed');
CREATE CONSTRAINT TRIGGER c AFTER UPDATE ON gadgets FOR EACH ROW EXECUTE FUNCTION note_change('changed', 1);
GRANT ALL ON gadgets TO PUBLIC;
";

#[test]
fn a_trigger_with_arguments_parses_and_later_statements_keep_their_place() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("schema.sql"), SCHEMA).expect("write schema");
    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--format", "gcc", "--dialect", "postgres", "schema.sql"])
        .current_dir(dir.path())
        .output()
        .expect("run scythe audit");
    let report = String::from_utf8(output.stdout).expect("utf-8 report");

    assert!(!report.contains("SC-PARSE"), "{report}");
    assert!(report.contains("schema.sql:5:1"), "{report}");
    assert!(report.contains("[SC-SEC03]"), "{report}");
}

#[test]
fn a_configured_schema_with_trigger_arguments_loads() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("schema.sql"), SCHEMA).expect("write schema");
    std::fs::write(
        dir.path().join("q.sql"),
        "-- @name Q\n-- @returns :many\nSELECT id FROM gadgets;\n",
    )
    .expect("write queries");
    std::fs::write(
        dir.path().join("scythe.toml"),
        "[scythe]\nversion = \"1\"\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"q.sql\"]\noutput = \"out\"\n",
    )
    .expect("write config");
    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["audit", "--format", "gcc"])
        .current_dir(dir.path())
        .output()
        .expect("run scythe audit");
    let report = String::from_utf8(output.stdout).expect("utf-8 report");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(report.contains("[SC-SEC03]"), "{report}{stderr}");
    assert!(!report.contains("SC-PARSE"), "{report}");
}
