use tokio_postgres::Client;

use crate::error::InspectError;

use super::{IntrospectOptions, ObjectCatalog};

// Not implemented yet: returns an empty catalog, which the live tests reject.
pub(super) async fn fetch(_client: &Client, _options: &IntrospectOptions) -> Result<ObjectCatalog, InspectError> {
    let mut catalog = ObjectCatalog::default();
    catalog.sort();
    Ok(catalog)
}
