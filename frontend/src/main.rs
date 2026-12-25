use frontend::app::App;

pub fn main() {
    wasm_logger::init(wasm_logger::Config::default());
    frontend::services::finish_playing_as_user();
    yew::Renderer::<App>::new().render();
}
