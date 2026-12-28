//! Custom provider → the shared vendor outcome.
//!
//! A custom provider's shape *is* the generic report shape, so the report
//! projects it from the snapshot directly.

use crate::usage::VendorSnapshot;
use crate::vendor::VendorOutcome;

use super::fetch::FetchOutcome;

impl From<FetchOutcome> for VendorOutcome {
    fn from(o: FetchOutcome) -> Self {
        o.map(VendorSnapshot::Custom)
    }
}
