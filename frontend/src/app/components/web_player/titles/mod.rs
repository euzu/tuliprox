mod backdrop;
mod model;
mod preview;
mod title_details;
mod titles_view;

pub use self::{
    model::PlayRequest,
    title_details::{TitleDetails, TitleDetailsProps},
    titles_view::{TitlesView, TitlesViewProps},
};
pub use crate::services::TitleKind;
