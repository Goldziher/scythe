use std::future::Future;
use std::pin::pin;
use std::task::{Context, Waker};

use tokio_postgres::Client;

// Ends a read's transaction if the read is dropped before it has: the caller's
// connection would otherwise stay in it.
pub(crate) struct RollbackOnDrop<'a>(pub(crate) Option<&'a Client>);

impl Drop for RollbackOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(client) = self.0 {
            // `tokio_postgres` queues the statement on the first poll, behind
            // whatever the dropped read had queued; the reply is not needed.
            let rollback = pin!(client.batch_execute("ROLLBACK"));
            let _ = rollback.poll(&mut Context::from_waker(Waker::noop()));
        }
    }
}
