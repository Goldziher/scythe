//! A file declares each composite type once, however its queries reach it (#455).

use std::fs;
use std::process::Command;

use assert_cmd::cargo::cargo_bin;
use tempfile::TempDir;

const SCHEMA: &str = "\
CREATE TYPE address AS (street TEXT, zip INT);
CREATE TABLE people (id INT PRIMARY KEY, home address);
";

const QUERIES: &str = "\
-- @name AllPeople
-- @returns :many
SELECT * FROM people;

-- @name Homes
-- @returns :many
SELECT home FROM people;
";

fn generate(backend: &str, layout: &str) -> String {
    generate_from(SCHEMA, QUERIES, backend, layout)
}

fn generate_from(schema: &str, queries: &str, backend: &str, layout: &str) -> String {
    let project = TempDir::new().expect("tempdir");
    let config = format!(
        "[scythe]\nversion = \"1\"\n\n[[sql]]\nname = \"main\"\nengine = \"postgresql\"\n\
         schema = [\"schema.sql\"]\nqueries = [\"queries.sql\"]\n\n\
         [[sql.gen]]\nbackend = \"{backend}\"\noutput = \"gen\"\n{layout}"
    );
    for (name, contents) in [
        ("scythe.toml", config.as_str()),
        ("schema.sql", schema),
        ("queries.sql", queries),
    ] {
        fs::write(project.path().join(name), contents).expect("write");
    }
    let output = Command::new(cargo_bin!("scythe"))
        .arg("generate")
        .current_dir(project.path())
        .output()
        .expect("run scythe generate");
    assert!(
        output.status.success(),
        "{backend}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::read_dir(project.path().join("gen"))
        .expect("output directory")
        .map(|entry| fs::read_to_string(entry.expect("entry").path()).expect("generated file"))
        .collect()
}

#[test]
fn a_table_model_and_a_column_of_its_composite_declare_it_once() {
    for (backend, declaration) in [
        ("rust-sqlx", "pub struct Address {"),
        ("rust-tokio-postgres", "pub struct Address {"),
        ("go-pgx", "type Address struct"),
        ("java-jdbc", "public record Address("),
        ("java-r2dbc", "public record Address("),
        ("kotlin-jdbc", "data class Address("),
        ("csharp-npgsql", "record Address("),
        ("python-asyncpg", "class Address:"),
        ("typescript-pg", "interface Address {"),
        ("ruby-pg", "Address = Data.define("),
        ("elixir-postgrex", "defmodule Address do"),
        ("php-pdo", "class Address "),
    ] {
        let generated = generate(backend, "");
        assert_eq!(generated.matches(declaration).count(), 1, "{backend}:\n{generated}");
    }
}

#[test]
fn python_declares_a_composite_before_the_model_that_names_it() {
    let generated = generate("python-asyncpg", "");
    let composite = generated.find("class Address:").expect("composite");
    let model = generated.find("class People:").expect("model");
    assert!(composite < model, "{generated}");
}

#[test]
fn a_per_file_layout_declares_a_composite_once() {
    let generated = generate("typescript-pg", "output_layout = \"per_file\"\n");
    assert_eq!(generated.matches("interface Address {").count(), 1, "{generated}");
}

/// One query of the table reaches no composite its model does not, the other reaches one more.
#[test]
fn queries_of_a_table_that_reach_different_composites_share_its_model() {
    let schema = "\
CREATE TYPE pt AS (x INT);
CREATE TYPE other AS (y INT);
CREATE TABLE t (id INT PRIMARY KEY, o other);
CREATE TABLE u (id INT PRIMARY KEY, t_id INT NOT NULL, spot pt NOT NULL);
";
    let queries = "\
-- @name AllU
-- @returns :many
SELECT * FROM u;

-- @name Filtered
-- @returns :many
SELECT * FROM u WHERE EXISTS (SELECT 1 FROM t WHERE t.id = u.t_id AND t.o = $1);
";
    for backend in ["rust-sqlx", "go-pgx", "typescript-pg", "python-asyncpg"] {
        let generated = generate_from(schema, queries, backend, "");
        assert!(generated.contains("Other"), "{backend}:\n{generated}");
    }
}
