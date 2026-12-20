# Horme for Diesel 2.4

The source is from [Horme 0.4.0](https://github.com/horme-rs/horme/tree/5b579f454ac0361fc37907244c0be4ee31ea8e85/crates/horme)
by Chrislearn Young, licensed under Apache-2.0 (see the repository LICENSE).
The manifest selects Diesel 2.4 and diesel-async 0.10 and keeps the pool
features needed by the embedded server. The query traits use Diesel 2.4's
RunQueryDslSupport marker.

Pasion requires Diesel 2.4. Palpo still requests Horme 0.4 and diesel-async
0.9, which normally restrict Diesel to 2.3. The sibling diesel-async crate
forwards Palpo's imports and features to the same 0.10 implementation used
by Pasion and the host. Remove both Cargo patches and the Dockerfile copy
when Palpo and Horme support Diesel 2.4 together.
