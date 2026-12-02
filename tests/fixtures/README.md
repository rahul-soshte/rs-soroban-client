# Binding macro inputs

- `native-client.wasm`: a build of `tests/contracts/native` using its documented
  Wasm release command.
- `native-client.xdr`: the binary `SCSpecEntry` stream from that Wasm's
  `contractspecv0` custom section. The integration test checks that both inputs
  produce the same interface.
- `bindings-edge-cases.xdr`: a small synthetic interface for Rust keyword fields,
  numeric tuple-struct fields, empty structs, empty tuple union cases and
  reserved client method names.

These snapshots let macro tests compile offline without installing a Wasm target
or building a contract first. When the native fixture interface changes,
refresh both native snapshots and deploy that matching fixture for live tests.
