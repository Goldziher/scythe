//! An enum used only as the element of a list is still declared.

use std::process::Command;

#[test]
fn enum_reachable_only_through_a_list_parameter_is_declared() {
    let project = tempfile::tempdir().expect("temp dir");
    let root = project.path();
    let write = |name: &str, contents: &str| std::fs::write(root.join(name), contents).expect("write fixture");
    write(
        "schema.sql",
        "CREATE TYPE mood AS ENUM ('happy', 'sad');\nCREATE TABLE things (id INT PRIMARY KEY, mood mood NOT NULL);\n",
    );
    write(
        "queries.sql",
        "-- @name ByMoods\n-- @returns :many\nSELECT id FROM things WHERE mood = ANY($1);\n",
    );
    write(
        "scythe.toml",
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\n\
         [[sql.gen]]\nbackend = \"java-jdbc\"\noutput = \"out\"\n",
    );

    let output = Command::new(env!("CARGO_BIN_EXE_scythe"))
        .args(["generate"])
        .current_dir(root)
        .output()
        .expect("run scythe");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    let generated = std::fs::read_to_string(root.join("out/Queries.java")).expect("generated file");
    assert!(generated.contains("public enum Mood {"), "{generated}");
}
