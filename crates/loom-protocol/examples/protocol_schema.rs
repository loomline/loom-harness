//! Print the committed protocol schema document to stdout.
//!
//! Run with `cargo run -p loom-protocol --example protocol_schema` to refresh
//! `docs/protocol/schema.json`.

fn main() {
    print!("{}", loom_protocol::protocol_schema_json());
}
