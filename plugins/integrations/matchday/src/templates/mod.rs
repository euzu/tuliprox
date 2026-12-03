//! Template engine: variables, conditions, filters and default templates.
//!
//! Rendering is pure: the caller passes the event data and the render settings
//! (timezone, now, display preferences), and gets resolved text back. Unknown
//! variables stay literal; known variables with missing data resolve empty.

pub mod conditions;
pub mod context;
pub mod filters;
pub mod league_info;
pub mod model;
pub mod naming;
pub mod resolver;
pub mod variables;

#[cfg(test)]
pub(crate) mod testing;

#[cfg(test)]
mod goldens;

#[cfg(test)]
mod sweep;

pub use conditions::{
    resolve_conditional, select_description, ConditionEvaluator, ConditionRow, ConditionSelector, Selection, TraceRow,
};
pub use context::{GameContext, RenderSettings, TeamChannelContext, TemplateContext};
pub use model::{FillerTemplate, OffseasonTemplate, Template, TemplateFlags, TemplateType, TemplateVideo};
pub use naming::MatchupOrder;
pub use resolver::{apply_art_base_url, rewrite_legacy_tokens, TemplateResolver};
pub use variables::{Category, SuffixRules, TemplateScope, VariableDefinition};
