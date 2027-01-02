//! Integration entry point for S10 adapter and doctor tests; fixtures and
//! test groups live in submodules to keep each file focused.

#[path = "adapters_and_doctor/bypass.rs"]
mod bypass;
#[path = "adapters_and_doctor/connect.rs"]
mod connect;
#[path = "adapters_and_doctor/contract.rs"]
mod contract;
#[path = "adapters_and_doctor/field_edits.rs"]
mod field_edits;
#[path = "adapters_and_doctor/restore.rs"]
mod restore;
#[path = "adapters_and_doctor/scrub.rs"]
mod scrub;
#[path = "adapters_and_doctor/shared.rs"]
mod shared;
#[path = "adapters_and_doctor/storage.rs"]
mod storage;
#[path = "adapters_and_doctor/support.rs"]
mod support;
