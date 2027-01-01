use frontend::app::App;

pub fn main() {
    wasm_logger::init(wasm_logger::Config::default());
    frontend::services::capture_setup_token_from_url();
    frontend::services::finish_playing_as_user();
    yew::Renderer::<App>::new().render();
}
