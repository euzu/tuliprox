use crate::model::{InputRefreshPolicy, InputType};
use serde::{Deserialize, Serialize};

/// One request-local acquisition before the common target pipeline.
/// Provider actions keep the existing policy domain; Rescan is local discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "policy", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputUpdateAction {
    Provider(InputRefreshPolicy),
    Rescan,
    Rebuild,
}

/// Stable input identity and its manual action. Target selection stays on the update request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputUpdateRequest {
    pub input_id: u16,
    pub action: InputUpdateAction,
}

/// The single capability contract shared by cards and backend request validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputUpdateCapabilities {
    Manual { policies: &'static [InputRefreshPolicy] },
    Rescan,
    Rebuild,
    BulkOnly,
    Disabled,
}

impl InputUpdateCapabilities {
    #[must_use]
    pub const fn for_input_type(input_type: InputType, enabled: bool) -> Self {
        if !enabled {
            return Self::Disabled;
        }
        match input_type {
            InputType::Xtream
            | InputType::Stalker
            | InputType::M3u
            | InputType::XtreamBatch
            | InputType::StalkerBatch
            | InputType::M3uBatch
            | InputType::Plugin => Self::Manual {
                policies: &[InputRefreshPolicy::NORMAL, InputRefreshPolicy::REFRESH, InputRefreshPolicy::FORCE],
            },
            InputType::Plex | InputType::Jellyfin | InputType::Emby | InputType::Silo => {
                Self::Manual { policies: &[InputRefreshPolicy::NORMAL, InputRefreshPolicy::REFRESH] }
            }
            InputType::Library | InputType::MusicLibrary => Self::Rescan,
            InputType::MusicRadio | InputType::TvChannel => Self::Rebuild,
            InputType::Staged => Self::BulkOnly,
        }
    }

    #[must_use]
    pub const fn policies(self) -> &'static [InputRefreshPolicy] {
        match self {
            Self::Manual { policies } => policies,
            Self::Rescan | Self::Rebuild | Self::BulkOnly | Self::Disabled => &[],
        }
    }

    #[must_use]
    pub fn supports(self, policy: InputRefreshPolicy) -> bool { self.policies().contains(&policy) }

    #[must_use]
    pub fn supports_action(self, action: InputUpdateAction) -> bool {
        match action {
            InputUpdateAction::Provider(policy) => self.supports(policy),
            InputUpdateAction::Rescan => self == Self::Rescan,
            InputUpdateAction::Rebuild => self == Self::Rebuild,
        }
    }

    #[must_use]
    pub const fn rebuilds_targets(self) -> bool { matches!(self, Self::Manual { .. } | Self::Rescan | Self::Rebuild) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_update_request_capabilities_cover_all_types_and_never_invent_force() {
        let cases = [
            (InputType::Xtream, 3),
            (InputType::Stalker, 3),
            (InputType::M3u, 3),
            (InputType::Plex, 2),
            (InputType::Library, 0),
            (InputType::MusicLibrary, 0),
            (InputType::Jellyfin, 2),
            (InputType::Emby, 2),
            (InputType::Silo, 2),
            (InputType::M3uBatch, 3),
            (InputType::XtreamBatch, 3),
            (InputType::StalkerBatch, 3),
            (InputType::Staged, 0),
            (InputType::Plugin, 3),
        ];
        for (input_type, count) in cases {
            let capabilities = InputUpdateCapabilities::for_input_type(input_type, true);
            assert_eq!(capabilities.policies().len(), count, "{input_type}");
            assert_eq!(capabilities.supports(InputRefreshPolicy::FORCE), count == 3);
            assert_eq!(
                capabilities.supports_action(InputUpdateAction::Rescan),
                matches!(input_type, InputType::Library | InputType::MusicLibrary)
            );
            assert_eq!(InputUpdateCapabilities::for_input_type(input_type, false), InputUpdateCapabilities::Disabled);
        }
    }

    #[test]
    fn tv_channel_and_music_radio_rebuild_without_a_library_rescan() {
        for input_type in [InputType::TvChannel, InputType::MusicRadio] {
            let capabilities = InputUpdateCapabilities::for_input_type(input_type, true);
            assert!(
                !capabilities.supports_action(InputUpdateAction::Rescan),
                "{input_type} must not offer a library rescan"
            );
            assert!(capabilities.rebuilds_targets(), "{input_type} must still rebuild its targets");
            assert_eq!(capabilities, InputUpdateCapabilities::Rebuild);
            assert!(capabilities.supports_action(InputUpdateAction::Rebuild));
            assert!(!capabilities.supports_action(InputUpdateAction::Provider(InputRefreshPolicy::NORMAL)));
        }
        for input_type in [InputType::Library, InputType::MusicLibrary] {
            let capabilities = InputUpdateCapabilities::for_input_type(input_type, true);
            assert_eq!(capabilities, InputUpdateCapabilities::Rescan);
            assert!(capabilities.supports_action(InputUpdateAction::Rescan));
            assert!(!capabilities.supports_action(InputUpdateAction::Rebuild));
        }
    }
}
