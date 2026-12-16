//! Agent configuration module.

use crate::prelude::*;
use atoman::Config;

/// Agent configuration.
#[derive(Default, Clone, Debug, Serialize, Deserialize, Config)]
pub struct Config {}
