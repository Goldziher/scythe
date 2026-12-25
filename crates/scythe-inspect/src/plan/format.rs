//! The plan: its JSON form, its fingerprint and its human-readable rendering.

use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_postgres::Client;

use crate::error::InspectError;
use crate::objects::{IntrospectOptions, ObjectCatalog, ObjectRef, UnsupportedObject, introspect_side};

use super::change::Operation;
use super::{CompareOptions, Comparison};

/// The version of the JSON form of a [`Plan`].
pub const FORMAT_VERSION: u32 = 1;

// Server-deparsed text is schema qualified and was written under these, so it
// has to be read back under them.
pub(super) const SESSION: [&str; 6] = [
    "SET search_path = pg_catalog",
    "SET check_function_bodies = off",
    "SET standard_conforming_strings = on",
    "SET datestyle = 'ISO, YMD'",
    "SET intervalstyle = 'postgres'",
    "SET timezone = 'UTC'",
];

/// The options a plan was made with. `apply` reads the live catalog with the
/// same schemas.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanOptions {
    pub schemas: Vec<String>,
    pub grants: bool,
    pub ownership: bool,
}

/// Where a step belongs. Steps are sorted by the dependencies between their
/// objects and, among those that are ready, by this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// What has to be committed before anything else uses it: new enum values.
    Preamble,
    /// Drops that later steps need out of the way.
    Clear,
    Schemas,
    Extensions,
    Types,
    Sequences,
    Tables,
    Columns,
    Functions,
    Views,
    Indexes,
    Constraints,
    Triggers,
    RowSecurity,
    Policies,
    Ownership,
    Grants,
    Comments,
    Drops,
}

/// One statement of a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// The position in the plan, from 1.
    pub id: u32,
    pub phase: Phase,
    /// The object, named as `dependencies` names it.
    pub object: ObjectRef,
    pub operation: Operation,
    /// One SQL statement, without a trailing semicolon.
    pub sql: String,
    /// Loses data.
    pub destructive: bool,
    /// Blocks writes for longer than a catalog update.
    pub locking: bool,
    /// Can widen access.
    pub security: bool,
    /// False for what has to be committed on its own, before the transaction
    /// that holds the other steps. Such steps come first.
    pub transactional: bool,
}

impl Step {
    /// The operation and object, such as `drop table app.notes`, on one line
    /// and with control characters escaped.
    pub fn summary(&self) -> String {
        printable(&describe(self))
    }
}

/// The statements that turn the live database into the desired state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub format_version: u32,
    pub server_major: i32,
    pub options: PlanOptions,
    /// SHA-256 of the live catalog the plan was made from, see [`fingerprint`].
    pub fingerprint: String,
    /// Session settings the steps have to run under.
    pub session: Vec<String>,
    /// In the order they have to run.
    pub steps: Vec<Step>,
    /// What cannot be planned. There are no steps while this is not empty.
    pub unsupported: Vec<UnsupportedObject>,
}

impl Plan {
    /// Plan the changes of `comparison`, which was made with `options`.
    ///
    /// Anything that cannot be planned is listed in [`Self::unsupported`] and
    /// leaves the plan without steps.
    pub fn new(comparison: &Comparison, options: &CompareOptions) -> Self {
        let compared = options.diff_options();
        let options = PlanOptions {
            schemas: options.schemas.clone(),
            grants: options.grants,
            ownership: options.ownership,
        };
        let (steps, unsupported) = super::emit::steps(comparison, &options, &compared);
        Self {
            format_version: FORMAT_VERSION,
            server_major: comparison.live.server_major,
            fingerprint: fingerprint(&comparison.live),
            session: SESSION.map(String::from).to_vec(),
            options,
            steps,
            unsupported,
        }
    }

    /// Whether there is nothing to do and nothing that stops the plan.
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty() && self.unsupported.is_empty()
    }

    /// The JSON form.
    ///
    /// # Errors
    ///
    /// [`InspectError::PlanFormat`] when serialisation fails.
    pub fn to_json(&self) -> Result<String, InspectError> {
        serde_json::to_string_pretty(self).map_err(|error| InspectError::PlanFormat {
            reason: error.to_string(),
        })
    }

    /// Read the JSON form.
    ///
    /// # Errors
    ///
    /// [`InspectError::PlanFormat`] when `json` is not a plan of
    /// [`FORMAT_VERSION`].
    pub fn from_json(json: &str) -> Result<Self, InspectError> {
        #[derive(Deserialize)]
        struct Version {
            format_version: u32,
        }
        let invalid = |error: serde_json::Error| InspectError::PlanFormat {
            reason: error.to_string(),
        };
        // The version first: a later format need not parse as this one.
        let Version { format_version } = serde_json::from_str(json).map_err(invalid)?;
        if format_version != FORMAT_VERSION {
            return Err(InspectError::PlanFormat {
                reason: format!("format version {format_version}, this release reads {FORMAT_VERSION}"),
            });
        }
        serde_json::from_str(json).map_err(invalid)
    }
}

/// The SHA-256, in hex, of the serialised catalog.
pub fn fingerprint(catalog: &ObjectCatalog) -> String {
    // A catalog holds only strings, numbers, booleans and lists of them.
    let bytes = serde_json::to_vec(catalog).unwrap_or_default();
    Sha256::digest(bytes).iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

/// The [`fingerprint`] of the database behind `client`, read as
/// [`compare_with_schema_files`](super::compare_with_schema_files) reads the
/// live side. `client` has to be idle.
///
/// # Errors
///
/// [`InspectError::Query`] when a catalog query fails.
pub async fn live_fingerprint(client: &Client, options: &PlanOptions) -> Result<String, InspectError> {
    Ok(fingerprint(&live_catalog(client, options).await?))
}

// The live side as a plan made with `options` reads it.
pub(super) async fn live_catalog(client: &Client, options: &PlanOptions) -> Result<ObjectCatalog, InspectError> {
    let read = IntrospectOptions {
        schemas: options.schemas.clone(),
        grants: true,
    };
    introspect_side(client, &read).await
}

// Names, comments and bodies come from the database, and a terminal obeys the
// escape sequences in them.
pub(super) fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        // The `\r` of a line break is part of the string it is in.
        let kept = matches!(c, '\n' | '\t') || c == '\r' && chars.peek() == Some(&'\n');
        if c.is_control() && !kept {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.unsupported.is_empty() {
            writeln!(f, "No plan: {} object(s) cannot be planned.", self.unsupported.len())?;
            for object in &self.unsupported {
                let name = [object.schema.as_str(), object.name.as_str()]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(".");
                writeln!(f, "  {}: {}", printable(&object.kind), printable(&name))?;
            }
            return Ok(());
        }
        if self.steps.is_empty() {
            return writeln!(f, "No changes.");
        }
        for step in &self.steps {
            let flags: Vec<&str> = [
                (step.destructive, "destructive"),
                (step.locking, "locking"),
                (step.security, "security"),
                (!step.transactional, "non-transactional"),
            ]
            .into_iter()
            .filter_map(|(set, name)| set.then_some(name))
            .collect();
            let flags = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(", "))
            };
            writeln!(f, "-- {}. {}{flags}", step.id, printable(&describe(step)))?;
            let sql = printable(&step.sql);
            if sql != step.sql {
                writeln!(f, "-- not executable as shown: control characters are escaped")?;
            }
            writeln!(f, "{sql};")?;
        }
        let count = |flag: fn(&Step) -> bool| self.steps.iter().filter(|step| flag(step)).count();
        writeln!(
            f,
            "\n{} step(s): {} destructive, {} locking, {} security.",
            self.steps.len(),
            count(|s| s.destructive),
            count(|s| s.locking),
            count(|s| s.security)
        )
    }
}

// `alter column app.notes.body`; a line break in a name would start a new line
// of SQL in the rendering.
pub(super) fn describe(step: &Step) -> String {
    let ObjectRef {
        kind,
        schema,
        name,
        member,
    } = &step.object;
    let path: Vec<&str> = [schema, name, member]
        .into_iter()
        .map(String::as_str)
        .filter(|part| !part.is_empty())
        .collect();
    let operation = format!("{:?}", step.operation).to_lowercase();
    let kind = format!("{kind:?}").to_lowercase();
    format!("{operation} {kind} {}", path.join(".")).replace(['\n', '\r'], " ")
}
