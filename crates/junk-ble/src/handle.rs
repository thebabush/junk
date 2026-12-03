//! The adapter and peripheral handles, as this crate's own types.
//!
//! btleplug's are wrapped rather than re-exported, so a shell names only `junk-ble`'s API
//! and never the backend's (`turboflex.kdl`: no shell depends on btleplug). Changing or
//! upgrading the backend then touches this crate and no shell.

use std::fmt;

/// The machine's Bluetooth adapter, as [`adapter`](crate::adapter) finds it: what
/// [`scan`](crate::scan), [`radio`](crate::radio) and [`BleLink::open`](crate::BleLink::open)
/// take. Cloning it is cheap; clones share the one adapter.
#[derive(Clone)]
pub struct Adapter(pub(crate) btleplug::platform::Adapter);

impl fmt::Debug for Adapter {
    // Not every backend's adapter is `Debug`, and none says anything worth reading.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Adapter")
    }
}

/// Which peripheral, as a [`scan`](crate::scan) reported it: a UUID the system assigned on
/// Apple platforms, a Bluetooth address elsewhere. Its text is what [`choose`](crate::choose)
/// matches exactly.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeripheralId(pub(crate) btleplug::platform::PeripheralId);

impl fmt::Display for PeripheralId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
