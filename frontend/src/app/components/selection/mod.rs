//! Reusable selection parts for paged tables: row and page checkboxes, a
//! selection state with a "select all matches" mode, a regex select
//! field, and the bulk action bar. Callback driven and generic over the
//! id and filter types, so a view owns the state and the server calls.

mod bulk_action_bar;
mod checkbox;
mod regex_select_field;
mod selection_state;

pub use self::{
    bulk_action_bar::*,
    checkbox::*,
    regex_select_field::*,
    selection_state::{Selection, SelectionTarget},
};
