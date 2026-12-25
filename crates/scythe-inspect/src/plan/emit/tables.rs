//! Tables and their columns.

use std::collections::BTreeSet;

use crate::objects::{
    ColumnObject, ObjectCatalog, ObjectKind, ObjectRef, SequenceSettings, TableObject, TypeDefinition,
};

use super::super::change::{Change, Operation, Sides};
use super::super::diff::object_ref;
use super::super::format::Phase;
use super::sql::{dollar_quoted, ident, literal, option_changes, options, qualified};
use super::under_database_settings;
use super::{Emitter, Role, column_ref};

pub(super) fn find_table<'a>(catalog: &'a ObjectCatalog, schema: &str, name: &str) -> Option<&'a TableObject> {
    catalog.tables.iter().find(|t| t.schema == schema && t.name == name)
}

fn find_column<'a>(table: Option<&'a TableObject>, name: &str) -> Option<&'a ColumnObject> {
    table?.columns.iter().find(|c| c.name == name)
}

// How far below its topmost parent a partition is: a parent's column steps
// reach its partitions, so they come before the partitions' own.
fn depth(catalog: &ObjectCatalog, table: &TableObject) -> u32 {
    let mut found = 0;
    let mut current = table;
    while let Some(parent) = current
        .partition_of
        .as_ref()
        .and_then(|of| find_table(catalog, &of.parent.schema, &of.parent.name))
    {
        found += 1;
        current = parent;
    }
    found
}

fn identity_sequence(schema: &str, name: Option<&String>, settings: Option<&SequenceSettings>) -> String {
    let (Some(name), Some(s)) = (name, settings) else {
        return String::new();
    };
    format!(
        " (SEQUENCE NAME {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {} {}CYCLE)",
        qualified(schema, name),
        s.start,
        s.increment,
        s.minimum,
        s.maximum,
        s.cache,
        if s.cycle { "" } else { "NO " }
    )
}

// The column as `CREATE TABLE` and `ADD COLUMN` write it, without its default.
fn column_definition(schema: &str, column: &ColumnObject, default: Option<&String>) -> String {
    let mut out = format!("{} {}", ident(&column.name), column.sql_type);
    if let Some(collation) = &column.collation {
        out.push_str(&format!(" COLLATE {collation}"));
    }
    if let Some(default) = default {
        out.push_str(&format!(" DEFAULT {default}"));
    }
    if let Some(generated) = &column.generated {
        let kind = if generated.stored { "STORED" } else { "VIRTUAL" };
        out.push_str(&format!(" GENERATED ALWAYS AS ({}) {kind}", generated.expression));
    }
    if let Some(identity) = &column.identity {
        let when = if identity.always { "ALWAYS" } else { "BY DEFAULT" };
        let sequence = identity_sequence(schema, identity.sequence_name.as_ref(), identity.sequence.as_ref());
        out.push_str(&format!(" GENERATED {when} AS IDENTITY{sequence}"));
    }
    if column.not_null {
        out.push_str(" NOT NULL");
    }
    out
}

fn create_table_sql(table: &TableObject) -> String {
    let unlogged = if table.unlogged { "UNLOGGED " } else { "" };
    let mut out = format!("CREATE {unlogged}TABLE {}", qualified(&table.schema, &table.name));
    if let Some(of) = &table.partition_of {
        out.push_str(&format!(
            " PARTITION OF {} {}",
            qualified(&of.parent.schema, &of.parent.name),
            of.bound
        ));
    } else {
        let columns: Vec<String> = table
            .columns
            .iter()
            .map(|c| column_definition(&table.schema, c, None))
            .collect();
        out.push_str(&format!(" ({})", columns.join(", ")));
    }
    if let Some(key) = &table.partition_key {
        out.push_str(&format!(" PARTITION BY {key}"));
    }
    if !table.options.is_empty() {
        out.push_str(&format!(" WITH ({})", options(&table.options)));
    }
    out
}

// Whether every value of `old` is one of `new` as it is stored, so that the
// change neither rewrites the table nor loses anything.
fn binary_coercible(old: &str, new: &str) -> bool {
    fn parts(sql_type: &str) -> (&str, Vec<u32>) {
        match sql_type.split_once('(') {
            Some((base, rest)) => {
                let numbers = rest.trim_end_matches(')').split(',');
                (base, numbers.filter_map(|n| n.trim().parse().ok()).collect())
            }
            None => (sql_type, Vec::new()),
        }
    }
    // An array, or a modifier in the middle of the name, is not taken apart.
    let opaque = |sql_type: &str| sql_type.ends_with("[]") || sql_type.contains('(') && !sql_type.ends_with(')');
    if opaque(old) || opaque(new) {
        return old == new;
    }
    let ((old_base, old_size), (new_base, new_size)) = (parts(old), parts(new));
    let widened = || new_size.is_empty() || (old_size.len() == 1 && new_size.len() == 1 && new_size[0] >= old_size[0]);
    match (old_base, new_base) {
        ("character varying", "character varying") | ("bit varying", "bit varying") => widened(),
        ("character varying", "text") | ("cidr", "inet") => true,
        ("text", "character varying") => new_size.is_empty(),
        ("numeric", "numeric") => {
            new_size.is_empty() || matches!((&old_size[..], &new_size[..]), ([p, s], [q, t]) if q >= p && s == t)
        }
        _ => old == new,
    }
}

// Whether converting the values of `old` to `new` may depend on `TimeZone`,
// `DateStyle` or `IntervalStyle`. Only types known not to are excluded.
fn reads_settings(old: &str, new: &str) -> bool {
    const FIXED: [&str; 18] = [
        "smallint",
        "integer",
        "bigint",
        "numeric",
        "real",
        "double precision",
        "boolean",
        "text",
        "character varying",
        "character",
        "bit",
        "bit varying",
        "uuid",
        "json",
        "jsonb",
        "bytea",
        "inet",
        "cidr",
    ];
    let fixed = |sql_type: &str| {
        let base = sql_type.trim_end_matches("[]");
        FIXED.contains(&base.split_once('(').map_or(base, |(name, _)| name))
    };
    !(fixed(old) && fixed(new))
}

// A default that is evaluated for each existing row rewrites the table.
fn may_rewrite(default: Option<&String>) -> bool {
    default.is_some_and(|d| d.contains('('))
}

// Whether evaluating `default` may read `TimeZone`, `DateStyle` or
// `IntervalStyle`. A constant was written under the plan's own settings, so
// only a call or a SQL value function such as `CURRENT_DATE` can.
fn reads_session(default: &str) -> bool {
    ["(", "CURRENT_", "LOCALTIME"]
        .iter()
        .any(|found| default.contains(found))
}

// The default a column of the domain `sql_type` takes when it has none.
fn domain_default<'a>(catalog: &'a ObjectCatalog, sql_type: &str) -> Option<&'a String> {
    let (schema, rest) = identifier(sql_type)?;
    let (name, "") = identifier(rest.strip_prefix('.')?)? else {
        return None;
    };
    let found = catalog.types.iter().find(|t| t.schema == schema && t.name == name)?;
    match &found.definition {
        TypeDefinition::Domain { default, .. } => default.as_ref(),
        _ => None,
    }
}

// The first identifier of `text`, unquoted, and what follows it.
fn identifier(text: &str) -> Option<(String, &str)> {
    let Some(quoted) = text.strip_prefix('"') else {
        let end = text.find(['.', '(', '[', ' ']).unwrap_or(text.len());
        return Some((text[..end].to_string(), &text[end..]));
    };
    let mut name = String::new();
    let mut rest = quoted;
    loop {
        let (part, after) = rest.split_once('"')?;
        name.push_str(part);
        match after.strip_prefix('"') {
            Some(more) => {
                name.push('"');
                rest = more;
            }
            None => return Some((name, after)),
        }
    }
}

// Whether adding a column of `sql_type` rewrites the table because of a domain:
// its constraints are checked, and a volatile default computed, for each row. A
// type of a schema that was not read may be such a domain.
fn domain_rewrites(catalog: &ObjectCatalog, sql_type: &str) -> bool {
    let Some((schema, rest)) = identifier(sql_type) else {
        return true;
    };
    // Unqualified names are the built-in types; arrays are not checked.
    let Some(rest) = rest.strip_prefix('.') else {
        return false;
    };
    let Some((name, rest)) = identifier(rest) else {
        return true;
    };
    if rest.ends_with("[]") {
        return false;
    }
    if !catalog.schemas.iter().any(|s| s.name == schema) {
        return true;
    }
    let found = catalog.types.iter().find(|t| t.schema == schema && t.name == name);
    match found.map(|t| &t.definition) {
        Some(TypeDefinition::Domain {
            base_type,
            default,
            not_null,
            constraints,
            ..
        }) => {
            *not_null || !constraints.is_empty() || may_rewrite(default.as_ref()) || domain_rewrites(catalog, base_type)
        }
        _ => false,
    }
}

// The tables `table` is a partition of, the nearest first.
pub(super) fn ancestors<'a>(
    catalog: &'a ObjectCatalog,
    table: &'a TableObject,
) -> impl Iterator<Item = &'a TableObject> {
    std::iter::successors(Some(table), |current| {
        let of = current.partition_of.as_ref()?;
        find_table(catalog, &of.parent.schema, &of.parent.name)
    })
    .skip(1)
}

// What the changes of the tables above do to a partition's column too.
#[derive(Default)]
struct Inherited {
    partition: bool,
    default: bool,
    not_null: bool,
    statistics: Option<Option<i32>>,
    storage: Option<Option<String>>,
}

// One `ALTER COLUMN` of a column that stays.
pub(super) struct Target<'a> {
    pub(super) object: &'a ObjectRef,
    pub(super) table: String,
    pub(super) rank: u32,
    pub(super) new_table: bool,
}

impl Emitter<'_> {
    pub(super) fn create_table(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(table) = find_table(self.desired, &object.schema, &object.name) else {
            return;
        };
        let rank = depth(self.desired, table);
        let sql = create_table_sql(table);
        self.fresh.insert(object.clone());
        let parent = table
            .partition_of
            .as_ref()
            .map(|of| object_ref(ObjectKind::Table, &of.parent.schema, &of.parent.name, ""));
        // Attaching locks the parent against everything, and reads its default
        // partition.
        let locks_parent = table
            .partition_of
            .as_ref()
            .is_some_and(|of| !self.new_table(&of.parent.schema, &of.parent.name));
        // A generation expression is part of this statement, while the column
        // may have steps of its own, which would otherwise take the dependency.
        // A partition inherits its parent's.
        let generated: BTreeSet<&str> = table
            .columns
            .iter()
            .filter(|c| c.generated.is_some() && parent.is_none())
            .map(|c| c.name.as_str())
            .collect();
        let used: Vec<ObjectRef> = self
            .desired
            .dependencies
            .iter()
            .filter(|edge| {
                let ObjectRef {
                    kind,
                    schema,
                    name,
                    member,
                } = &edge.dependent;
                *kind == ObjectKind::Column
                    && *schema == table.schema
                    && *name == table.name
                    && generated.contains(member.as_str())
            })
            .map(|edge| &edge.referenced)
            // Its own columns come with it. A function may share its name.
            .filter(|used| {
                !matches!(used.kind, ObjectKind::Table | ObjectKind::Column)
                    || used.schema != table.schema
                    || used.name != table.name
            })
            .cloned()
            .collect();
        let draft = self.push(Role::Define, Phase::Tables, object, operation, sql);
        draft.rank(rank).locking(locks_parent);
        draft.after.extend(used);
        if let Some(parent) = parent {
            draft.after(parent);
        } else {
            // A partition's own settings are changes of their own.
            for column in &table.columns {
                if let Some(default) = column.default.as_ref() {
                    let target = column_ref(&table.schema, &table.name, &column.name);
                    let sql = format!(
                        "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {default}",
                        qualified(&table.schema, &table.name),
                        ident(&column.name)
                    );
                    self.push(Role::Define, Phase::Columns, &target, Operation::Create, sql);
                }
                let target = column_ref(&table.schema, &table.name, &column.name);
                let at = Target {
                    object: &target,
                    table: qualified(&table.schema, &table.name),
                    rank,
                    new_table: true,
                };
                self.column_settings(&at, None, column);
            }
        }
    }

    pub(super) fn drop_table(&mut self, object: &ObjectRef, operation: Operation) {
        let Some(table) = find_table(self.live, &object.schema, &object.name) else {
            return;
        };
        self.outside_partitions(table);
        // A partition goes with its parent.
        let with_parent = table.partition_of.as_ref().is_some_and(|of| {
            find_table(self.desired, &of.parent.schema, &of.parent.name).is_none()
                && find_table(self.live, &of.parent.schema, &of.parent.name).is_some()
        });
        if with_parent {
            return;
        }
        let sql = format!("DROP TABLE {}", qualified(&table.schema, &table.name));
        let phase = self.drop_phase(object);
        self.push(Role::Drop, phase, object, operation, sql).destructive(true);
    }

    // A plan of some schemas must not drop what is in the others.
    fn outside_partitions(&mut self, table: &TableObject) {
        let live = self.live;
        let below = live
            .outside_partitions
            .iter()
            .filter(|p| p.table.schema == table.schema && p.table.name == table.name);
        for found in below {
            let partition = object_ref(ObjectKind::Table, &found.partition.schema, &found.partition.name, "");
            self.cannot("partition of a dropped table outside the selected schemas", &partition);
        }
    }

    pub(super) fn alter_table(&mut self, object: &ObjectRef, sides: &Sides<TableObject>) {
        let (Some(live), Some(desired)) = (&sides.live, &sides.desired) else {
            return;
        };
        let name = qualified(&desired.schema, &desired.name);
        if live.partition_of != desired.partition_of {
            match (&live.partition_of, &desired.partition_of) {
                (Some(old), Some(new)) if old.parent == new.parent => {
                    let parent = qualified(&new.parent.schema, &new.parent.name);
                    for (rank, action) in [
                        format!("DETACH PARTITION {name}"),
                        format!("ATTACH PARTITION {name} {}", new.bound),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let sql = format!("ALTER TABLE {parent} {action}");
                        self.push(Role::Follow, Phase::Tables, object, Operation::Alter, sql)
                            .rank(u32::from(rank > 0))
                            .locking(true);
                    }
                }
                // Detaching leaves the inherited constraints and indexes
                // behind.
                _ => self.cannot("change of a partition's parent", object),
            }
        }
        if live.unlogged != desired.unlogged {
            let logged = if desired.unlogged { "UNLOGGED" } else { "LOGGED" };
            let sql = format!("ALTER TABLE {name} SET {logged}");
            self.push(Role::Follow, Phase::Tables, object, Operation::Alter, sql)
                // An unlogged table is emptied after a crash and not replicated.
                .destructive(desired.unlogged)
                .locking(true);
        }
        for clause in option_changes(&live.options, &desired.options) {
            let sql = format!("ALTER TABLE {name} {clause}");
            self.push(Role::Follow, Phase::Tables, object, Operation::Alter, sql);
        }
    }

    pub(super) fn column(&mut self, change: &Change, sides: &Sides<ColumnObject>) {
        let object = &change.object;
        let Some(table) = find_table(self.desired, &object.schema, &object.name) else {
            return;
        };
        // Parents before partitions, then columns in their declared order: a
        // generated column may use one added with it.
        let position = table.columns.iter().position(|c| c.name == object.member);
        let at = Target {
            object,
            table: qualified(&object.schema, &object.name),
            rank: (depth(self.desired, table) << 16) | position.and_then(|p| u32::try_from(p).ok()).unwrap_or(0),
            new_table: self.new_table(&object.schema, &object.name),
        };
        match (&sides.live, &sides.desired) {
            (Some(live), None) => {
                // Generated columns first: they may use the others.
                let sql = format!("ALTER TABLE {} DROP COLUMN {}", at.table, ident(&live.name));
                self.push(Role::Drop, Phase::Drops, object, Operation::Drop, sql)
                    .rank(u32::from(live.generated.is_none()))
                    .destructive(true);
            }
            (None, Some(new)) if change.operation == Operation::Create => self.add_column(&at, table, new),
            (None, Some(new)) => self.partition_settings(&at, table, new),
            (Some(old), Some(new)) => {
                let inherited = self.inherited(table, &new.name);
                self.alter_column(&at, old, new, &inherited);
            }
            (None, None) => {}
        }
    }

    fn inherited(&self, table: &TableObject, column: &str) -> Inherited {
        let mut out = Inherited {
            partition: table.partition_of.is_some(),
            ..Inherited::default()
        };
        for above in ancestors(self.desired, table) {
            let live = find_table(self.live, &above.schema, &above.name);
            let (Some(old), Some(new)) = (find_column(live, column), find_column(Some(above), column)) else {
                continue;
            };
            out.default |= old.default != new.default;
            out.not_null |= old.not_null != new.not_null;
            // The nearest change is the one that stays.
            if old.statistics != new.statistics {
                out.statistics.get_or_insert(new.statistics);
            }
            if old.storage != new.storage {
                out.storage.get_or_insert_with(|| new.storage.clone());
            }
        }
        out
    }

    pub(super) fn alter_step(&mut self, at: &Target<'_>, action: &str, operation: Operation) -> &mut super::Draft {
        let sql = format!(
            "ALTER TABLE {} ALTER COLUMN {} {action}",
            at.table,
            ident(&at.object.member)
        );
        let draft = self.push(Role::Define, Phase::Columns, at.object, operation, sql);
        draft.rank(at.rank);
        draft
    }

    fn add_column(&mut self, at: &Target<'_>, table: &TableObject, column: &ColumnObject) {
        let mut sql = format!(
            "ALTER TABLE {} ADD COLUMN {}",
            at.table,
            column_definition(&table.schema, column, column.default.as_ref())
        );
        // The default fills the existing rows, as the database's settings have it.
        let default = column.default.as_ref();
        let filled = default.or_else(|| domain_default(self.desired, &column.sql_type));
        if filled.is_some_and(|d| reads_session(d)) {
            sql = under_database_settings(&sql);
        }
        let rewrites = column.generated.is_some()
            || column.identity.is_some()
            || may_rewrite(column.default.as_ref())
            || domain_rewrites(self.desired, &column.sql_type);
        self.push(Role::Define, Phase::Columns, at.object, Operation::Create, sql)
            .rank(at.rank)
            .locking(rewrites);
        self.column_settings(at, None, column);
    }

    // What a new partition, or a new column of the parent, needs for a
    // partition to differ from what it inherits.
    fn partition_settings(&mut self, at: &Target<'_>, table: &TableObject, column: &ColumnObject) {
        let parent = table
            .partition_of
            .as_ref()
            .and_then(|of| find_table(self.desired, &of.parent.schema, &of.parent.name));
        let inherited = find_column(parent, &column.name);
        let default = column.default.as_ref();
        if default != inherited.and_then(|c| c.default.as_ref()) {
            let action = default.map_or_else(|| "DROP DEFAULT".to_string(), |d| format!("SET DEFAULT {d}"));
            self.alter_step(at, &action, Operation::Alter);
        }
        if column.not_null && !inherited.is_some_and(|c| c.not_null) {
            self.alter_step(at, "SET NOT NULL", Operation::Alter)
                .locking(!at.new_table);
        }
        self.column_settings(at, inherited, column);
    }

    fn alter_column(&mut self, at: &Target<'_>, old: &ColumnObject, new: &ColumnObject, inherited: &Inherited) {
        // A partition's column is retyped with its parent's.
        let retyped = !inherited.partition && (old.sql_type != new.sql_type || old.collation != new.collation);
        if retyped {
            let collate = new
                .collation
                .as_ref()
                .map_or_else(String::new, |c| format!(" COLLATE {c}"));
            // No `USING`: an explicit cast truncates what an assignment
            // refuses.
            let coercible = binary_coercible(&old.sql_type, &new.sql_type);
            let mut sql = format!(
                "ALTER TABLE {} ALTER COLUMN {} TYPE {}{collate}",
                at.table,
                ident(&at.object.member),
                new.sql_type
            );
            if old.sql_type != new.sql_type && reads_settings(&old.sql_type, &new.sql_type) {
                sql = under_database_settings(&sql);
            }
            self.push(Role::Define, Phase::Columns, at.object, Operation::Alter, sql)
                .rank(at.rank)
                .destructive(!coercible)
                .locking(!coercible || old.collation != new.collation);
        }
        if old.generated != new.generated {
            self.generation(at, old, new);
        }
        // An identity column takes no default, so it goes before one is set.
        if old.identity.is_some() && new.identity.is_none() {
            self.identity(at, old, new);
        }
        let numbered = |column: &ColumnObject| column.default.as_ref().is_some_and(|d| d.starts_with("nextval("));
        if numbered(old) && new.identity.is_some() || old.identity.is_some() && numbered(new) {
            // The new sequence would start over among the numbers in use.
            self.cannot("change between a serial and an identity column", at.object);
        }
        let cleared = self.rebuild.defaults.contains(at.object);
        if new.generated.is_none() && (old.default != new.default || cleared || inherited.default) {
            match &new.default {
                Some(default) => {
                    self.alter_step(at, &format!("SET DEFAULT {default}"), Operation::Alter);
                }
                // A parent's default reaches a partition after it was cleared.
                None if !cleared || inherited.partition => {
                    self.alter_step(at, "DROP DEFAULT", Operation::Alter);
                }
                None => {}
            }
        }
        if new.not_null && (!old.not_null || inherited.not_null) {
            self.alter_step(at, "SET NOT NULL", Operation::Alter).locking(true);
        }
        if new.identity.is_some() {
            self.identity(at, old, new);
        }
        if old.not_null && !new.not_null {
            self.alter_step(at, "DROP NOT NULL", Operation::Alter);
        }
        let mut before = old.clone();
        if let Some(statistics) = inherited.statistics {
            before.statistics = statistics;
        }
        if let Some(storage) = &inherited.storage {
            before.storage.clone_from(storage);
        }
        self.column_settings(at, Some(&before), new);
    }

    fn generation(&mut self, at: &Target<'_>, old: &ColumnObject, new: &ColumnObject) {
        let version = self.live.server_major;
        match (&old.generated, &new.generated) {
            (Some(_), None) if version >= 13 => {
                self.alter_step(at, "DROP EXPRESSION", Operation::Alter);
            }
            (Some(before), Some(after)) if before.stored == after.stored && version >= 17 => {
                let action = format!("SET EXPRESSION AS ({})", after.expression);
                self.alter_step(at, &action, Operation::Alter).locking(after.stored);
            }
            _ => self.cannot("change of a generated column", at.object),
        }
    }

    fn identity(&mut self, at: &Target<'_>, old: &ColumnObject, new: &ColumnObject) {
        match (&old.identity, &new.identity) {
            (None, Some(identity)) => {
                let when = if identity.always { "ALWAYS" } else { "BY DEFAULT" };
                let sequence = identity_sequence(
                    &at.object.schema,
                    identity.sequence_name.as_ref(),
                    identity.sequence.as_ref(),
                );
                let action = format!("ADD GENERATED {when} AS IDENTITY{sequence}");
                // The new sequence starts over among the values the column holds.
                self.alter_step(at, &action, Operation::Alter)
                    .destructive(!at.new_table);
            }
            (Some(_), None) => {
                self.alter_step(at, "DROP IDENTITY", Operation::Alter).destructive(true);
            }
            (Some(before), Some(after)) => {
                if before.sequence_name != after.sequence_name {
                    self.cannot("change of an identity sequence's name", at.object);
                }
                if before.always != after.always {
                    let when = if after.always { "ALWAYS" } else { "BY DEFAULT" };
                    self.alter_step(at, &format!("SET GENERATED {when}"), Operation::Alter);
                }
                if let Some(s) = after.sequence.as_ref().filter(|s| before.sequence.as_ref() != Some(s)) {
                    let action = format!(
                        "SET START WITH {} SET INCREMENT BY {} SET MINVALUE {} SET MAXVALUE {} SET CACHE {} SET {}CYCLE",
                        s.start,
                        s.increment,
                        s.minimum,
                        s.maximum,
                        s.cache,
                        if s.cycle { "" } else { "NO " }
                    );
                    self.alter_step(at, &action, Operation::Alter);
                }
            }
            (None, None) => {}
        }
    }

    // `SET STATISTICS`, storage, compression and attribute options.
    pub(super) fn column_settings(&mut self, at: &Target<'_>, old: Option<&ColumnObject>, new: &ColumnObject) {
        if old.and_then(|c| c.statistics) != new.statistics {
            let action = format!("SET STATISTICS {}", new.statistics.unwrap_or(-1));
            self.alter_step(at, &action, Operation::Alter);
        }
        if old.and_then(|c| c.storage.as_ref()) != new.storage.as_ref() {
            match &new.storage {
                Some(storage) => {
                    self.alter_step(at, &format!("SET STORAGE {storage}"), Operation::Alter);
                }
                None => self.reset_storage(at),
            }
        }
        if old.and_then(|c| c.compression.as_ref()) != new.compression.as_ref() {
            let method = new.compression.as_deref().unwrap_or("DEFAULT");
            self.alter_step(at, &format!("SET COMPRESSION {method}"), Operation::Alter);
        }
        let live = old.map_or(&[][..], |c| &c.options);
        for clause in option_changes(live, &new.options) {
            self.alter_step(at, &clause, Operation::Alter);
        }
    }

    // `SET STORAGE DEFAULT` needs PostgreSQL 16; this reads the type's own.
    fn reset_storage(&mut self, at: &Target<'_>) {
        let prefix = format!(
            "ALTER TABLE {} ALTER COLUMN {} SET STORAGE ",
            at.table,
            ident(&at.object.member)
        );
        let body = format!(
            " BEGIN EXECUTE {} || (SELECT CASE t.typstorage WHEN 'p' THEN 'PLAIN' WHEN 'e' THEN 'EXTERNAL' \
             WHEN 'm' THEN 'MAIN' ELSE 'EXTENDED' END FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
             WHERE a.attrelid = {}::regclass AND a.attname = {}); END ",
            literal(&prefix),
            literal(&at.table),
            literal(&at.object.member)
        );
        let sql = format!("DO {}", dollar_quoted(&body));
        self.push(Role::Define, Phase::Columns, at.object, Operation::Alter, sql)
            .rank(at.rank);
    }

    // The defaults that stand in the way of a change, and those of them that
    // no change of the column sets again.
    pub(super) fn clear_defaults(&mut self) {
        for column in self.rebuild.defaults.clone() {
            let table = qualified(&column.schema, &column.name);
            let head = format!("ALTER TABLE {table} ALTER COLUMN {}", ident(&column.member));
            let sql = format!("{head} DROP DEFAULT");
            self.push(Role::Drop, Phase::Clear, &column, Operation::Alter, sql);
            let changed = self
                .changes
                .iter()
                .any(|c| c.object == column && matches!(c.detail, super::super::change::ChangeDetail::Column(_)));
            let desired = find_table(self.desired, &column.schema, &column.name);
            let default = find_column(desired, &column.member).and_then(|c| c.default.as_ref());
            let partition = desired.is_some_and(|table| table.partition_of.is_some());
            // A partition without a default loses the one its parent gets back.
            let action = match default {
                Some(default) => Some(format!("SET DEFAULT {default}")),
                None => partition.then(|| "DROP DEFAULT".to_string()),
            };
            if let Some(action) = action.filter(|_| !changed) {
                let rank = desired.map_or(0, |table| depth(self.desired, table) << 16);
                let sql = format!("{head} {action}");
                self.push(Role::Define, Phase::Columns, &column, Operation::Alter, sql)
                    .rank(rank);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::binary_coercible;

    #[test]
    fn should_tell_a_widening_from_a_rewrite() {
        for (old, new) in [
            ("character varying(8)", "character varying(16)"),
            ("character varying(8)", "character varying"),
            ("character varying(8)", "text"),
            ("text", "character varying"),
            ("numeric(10,2)", "numeric(12,2)"),
            ("numeric(10,2)", "numeric"),
            ("numeric(10,2)[]", "numeric(10,2)[]"),
        ] {
            assert!(binary_coercible(old, new), "{old} -> {new}");
        }
        for (old, new) in [
            ("character varying(16)", "character varying(8)"),
            ("text", "character varying(8)"),
            ("integer", "bigint"),
            ("numeric(10,2)", "numeric(12,4)"),
            ("timestamp without time zone", "timestamp with time zone"),
            ("numeric(12,4)[]", "numeric(12,0)[]"),
            ("character varying(16)[]", "character varying(8)[]"),
        ] {
            assert!(!binary_coercible(old, new), "{old} -> {new}");
        }
    }
}
