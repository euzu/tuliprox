use crate::model::macros;
use shared::model::{ScheduleConfigDto, ScheduleTaskType};

#[derive(Debug, Clone)]
pub struct ScheduleConfig {
    pub schedule: String,
    pub task_type: ScheduleTaskType,
    pub targets: Option<Vec<String>>,
    /// `EpgUpdate` only: the named EPG sources to download, `None` for all.
    pub epg_sources: Option<Vec<String>>,
    /// `PluginTask` only: the plugin id and its task id.
    pub plugin: Option<String>,
    pub task: Option<String>,
    /// `PlaylistUpdate` only: replace target contents after a successful run.
    pub replace_target_contents: bool,
}

macros::from_impl!(ScheduleConfig);
impl From<&ScheduleConfigDto> for ScheduleConfig {
    fn from(dto: &ScheduleConfigDto) -> Self {
        Self {
            schedule: dto.schedule.clone(),
            task_type: dto.task_type,
            targets: dto.targets.clone(),
            epg_sources: dto.epg_sources.clone(),
            plugin: dto.plugin.clone(),
            task: dto.task.clone(),
            replace_target_contents: dto.replace_target_contents,
        }
    }
}
impl From<&ScheduleConfig> for ScheduleConfigDto {
    fn from(dto: &ScheduleConfig) -> Self {
        Self {
            schedule: dto.schedule.clone(),
            task_type: dto.task_type,
            targets: dto.targets.clone(),
            epg_sources: dto.epg_sources.clone(),
            plugin: dto.plugin.clone(),
            task: dto.task.clone(),
            replace_target_contents: dto.replace_target_contents,
        }
    }
}
