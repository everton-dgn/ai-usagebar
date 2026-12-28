//! Anthropic Admin API glue for the shared report: the conversion of its fetch
//! outcome into a [`VendorOutcome`](crate::vendor::VendorOutcome).

use crate::vendor::VendorOutcome;

use super::fetch::FetchOutcome;

impl From<FetchOutcome> for VendorOutcome {
    fn from(o: FetchOutcome) -> Self {
        o.map(crate::usage::VendorSnapshot::AnthropicApi)
    }
}
