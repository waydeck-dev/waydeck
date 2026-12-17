# wayland-backend local patches

Base version: `wayland-backend 0.3.17` (crates.io), MIT licensed.

## `server_impl/common_poll.rs`: avoid panic when a client dies mid-request

`common_poll.rs` assigns the object data returned by a request callback with:

```rust
client.map.with(child_id.id, |obj| obj.data.user_data = child_data).unwrap();
```

If the callback kills the client (for example by raising a Wayland protocol
error), the client's object map can already have dropped the newly created
object. `with()` then returns `Err(())`, and the `unwrap()` panics the entire
compositor thread.

This happens in practice with Steam's Big Picture UI under XWayland: after the
Steam client self-update/restart, creating the new window triggers the panic and
Waydeck exits the active Moonlight stream.

The patch ignores the stale object id instead of panicking. This matches the
handling of the adjacent `(Some(child_id), None)` branch, which already allows
callbacks to omit data when the client is dead or killed.

`waydeck/Cargo.toml` redirects `wayland-backend` to this directory with
`[patch.crates-io]`. Remove the patch after upgrading to an upstream release
that contains an equivalent fix.
