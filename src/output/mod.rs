// What TermAl encodes as HTTP response bodies and SSE frames: the byte limit
// on it and the observation of its size.
//
// Children:
// - encoding: the byte budget for one encoded HTTP response body or SSE
//   frame (MAX_ENCODED_OUTPUT_BYTES), the bounded writer and the JSON and
//   SSE-frame encoders built on it, which fail rather than write past their
//   limit, the output-limit error response and SSE event, and the response
//   middleware that holds a body that is not an SSE stream to the budget.
// - size: the observation of output sizes. A size at or above the smallest
//   of OUTPUT_SIZE_BANDS is recorded in a fixed atomic slot chosen by
//   producer, stage, completeness and band. The stages are an HTTP body and
//   an SSE frame, both counted by the response middleware's body adapter from
//   the frames passing through it, and the native pre-write stage, which
//   http_serving::write_chunks reports through observe_output_size. A drain
//   reports each slot observed since the last drain. A size is what a stage
//   saw, not a count of bytes delivered to a client; this child sets no
//   limit.
//
// No child is re-exported here. Their items are named by path, as
// output::<child>::item, or through the glob imports in main.rs.
//
// New file. The two children were files at the top of src/:
// output_encoding.rs and output_size.rs.

pub(crate) mod encoding;
pub(crate) mod size;
