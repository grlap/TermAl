// What TermAl wraps around the HTTP connections and responses it serves,
// under the routes.
//
// Children:
// - panic_context: the route and session a host panic report may name for
//   the request in progress or the response still buffered on a connection,
//   the accept loop that serves the router with that per-connection slot,
//   and the capture of a panic's stack addresses (Windows only).
// - write_chunks: the response middleware that splits a body frame larger
//   than HTTP_WRITE_CHUNK_BYTES into frames of at most that size, and the
//   one report of a body whose bytes reach NATIVE_WRITE_REPORT_BAND. It also
//   scopes panic_context's request context around the handler.
//
// No child is re-exported here. Their items are named by path, as
// http_serving::<child>::item, or through the glob imports in main.rs.
//
// New file. The two children were files at the top of src/:
// http_panic_context.rs and http_write_chunks.rs.

pub(crate) mod panic_context;
pub(crate) mod write_chunks;
