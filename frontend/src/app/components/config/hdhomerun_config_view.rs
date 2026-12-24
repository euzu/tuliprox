use crate::{
    app::{
        components::{
            config::{
                config_page::{ConfigForm, ConfigPage},
                config_view_context::ConfigViewContext,
                hdhomerun_device_view::HdHomerunDeviceView,
                use_emit_config_form,
            },
            Card, NoContent, TextButton,
        },
        context::ConfigContext,
    },
    config_field_bool, edit_field_bool, generate_form_reducer, html_if,
    i18n::use_translation,
};
use log::error;
use shared::model::{HdHomeRunConfigDto, HdHomeRunDeviceConfigDto};
use yew::prelude::*;

const LABEL_ENABLED: &str = "LABEL.ENABLED";
const LABEL_DEVICE_AUTH: &str = "LABEL.DEVICE_AUTH";
const LABEL_DEVICES: &str = "LABEL.DEVICES";
const LABEL_SSDP_DISCOVERY: &str = "LABEL.SSDP_DISCOVERY";
const LABEL_PROPRIETARY_DISCOVERY: &str = "LABEL.PROPRIETARY_DISCOVERY";

generate_form_reducer!(
    state: HdHomeRunConfigFormState { form: HdHomeRunConfigDto },
    action_name: HdHomeRunConfigFormAction,
    fields {
        Enabled => enabled: bool,
        Auth => auth: bool,
        SsdpDiscovery => ssdp_discovery: bool,
        ProprietaryDiscovery => proprietary_discovery: bool,
        Devices => devices: Vec<HdHomeRunDeviceConfigDto>,
    }
);

#[component]
pub fn HdHomerunConfigView() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");

    let form_state: UseReducerHandle<HdHomeRunConfigFormState> =
        use_reducer(|| HdHomeRunConfigFormState { form: HdHomeRunConfigDto::default(), modified: false });
    // Every device form keeps its own state. A new revision rebuilds them all when the list is replaced
    // or a device in the middle goes away, so no form continues with the values of another device.
    let revision = use_state(|| 0_u32);
    let shown_mode = use_mut_ref(|| None::<bool>);

    {
        use_emit_config_form(&form_state, config_view_ctx.on_form_change.clone(), ConfigForm::HdHomerun);
    }

    {
        let form_state = form_state.clone();
        let revision = revision.clone();
        let shown_mode = shown_mode.clone();
        let hdhr_config = config_ctx.config.as_ref().and_then(|c| c.config.hdhomerun.clone());

        use_effect_with((hdhr_config, *config_view_ctx.edit_mode), move |(hdhr_cfg, mode)| {
            let config = hdhr_cfg.clone().unwrap_or_default();
            let is_mode_changed = shown_mode.replace(Some(*mode)) != Some(*mode);
            // The setup wizard hands every edit back as the new config. The forms already show it, and
            // rebuilding them would take the focus away while typing.
            if is_mode_changed || config.devices != form_state.form.devices {
                revision.set(revision.wrapping_add(1));
            }
            form_state.dispatch(HdHomeRunConfigFormAction::SetAll(config));
            || ()
        });
    }

    let handle_device_change = {
        let form_state = form_state.clone();
        Callback::from(move |(device_idx, device_modified, device): (usize, bool, HdHomeRunDeviceConfigDto)| {
            let devices = &form_state.form.devices;
            let changed = devices.get(device_idx).is_some_and(|slot| *slot != device);
            if !device_modified && !changed {
                return;
            }
            let mut devices = devices.clone();
            if let Some(slot) = devices.get_mut(device_idx) {
                *slot = device;
            }
            form_state.dispatch(HdHomeRunConfigFormAction::Devices(devices));
        })
    };

    let handle_add_device = {
        let form_state = form_state.clone();
        Callback::from(move |_| {
            let mut devices = form_state.form.devices.clone();
            let mut new_device = HdHomeRunDeviceConfigDto::default();
            let next_port = devices.iter().map(|d| d.port).max().unwrap_or(8901) + 1;
            new_device.port = next_port;
            new_device.name = format!("hdhr_{next_port}");
            if let Err(err) = new_device.prepare(devices.len() as u8, false) {
                error!("Failed to prepare hdhr device: {err}");
            }
            devices.push(new_device);
            form_state.dispatch(HdHomeRunConfigFormAction::Devices(devices));
        })
    };

    let handle_remove_device = {
        let form_state = form_state.clone();
        let revision = revision.clone();
        Callback::from(move |device_idx| {
            let mut devices = form_state.form.devices.clone();
            devices.remove(device_idx);
            form_state.dispatch(HdHomeRunConfigFormAction::Devices(devices));
            revision.set(revision.wrapping_add(1));
        })
    };

    let render_empty = || {
        html! {
            <div class="tp__hdhomerun-config-view__body tp__config-view-page__body">
                <Card class="tp__config-view__card">
                  <h1>{translate.t(LABEL_DEVICES)}</h1>
                  <NoContent
                    text={translate.t("MESSAGES.EMPTY_STATE.HDHOMERUN_DEVICES_TITLE")}
                    hint={translate.t("MESSAGES.EMPTY_STATE.HDHOMERUN_DEVICES_HINT")}
                  />
                </Card>
            </div>
        }
    };

    let edit_mode = *config_view_ctx.edit_mode.clone();

    let render_devices = |devices: &Vec<HdHomeRunDeviceConfigDto>| -> Html {
        if devices.is_empty() {
            render_empty()
        } else {
            html! {
                for (idx, entry) in devices.iter().enumerate() {
                    <HdHomerunDeviceView
                        key={format!("{}-{idx}", *revision)}
                        device_id={idx}
                        device={entry.clone()}
                        edit_mode={edit_mode}
                        on_form_change={handle_device_change.clone()}
                        on_remove={handle_remove_device.clone()}
                    />
                }
            }
        }
    };

    html! {
        <div class="tp__hdhomerun-config-view tp__config-view-page">
            <div class="tp__config-view-page__title">{translate.t(ConfigPage::HdHomerun.title_key())}</div>
            <div class="tp__hdhomerun-config-view__header tp__config-view-page__header">
              {if  edit_mode {
                 html! {
                 <>
                     { edit_field_bool!(form_state, translate.t(LABEL_ENABLED), enabled, HdHomeRunConfigFormAction::Enabled) }
                     { edit_field_bool!(form_state, translate.t(LABEL_DEVICE_AUTH), auth, HdHomeRunConfigFormAction::Auth) }
                     { edit_field_bool!(form_state, translate.t(LABEL_SSDP_DISCOVERY), ssdp_discovery, HdHomeRunConfigFormAction::SsdpDiscovery) }
                     { edit_field_bool!(form_state, translate.t(LABEL_PROPRIETARY_DISCOVERY), proprietary_discovery, HdHomeRunConfigFormAction::ProprietaryDiscovery) }
                 </>
                }
              } else {
                html! {
                <>
                    { config_field_bool!(&form_state.form, translate.t(LABEL_ENABLED), enabled) }
                    { config_field_bool!(&form_state.form, translate.t(LABEL_DEVICE_AUTH), auth) }
                    { config_field_bool!(&form_state.form, translate.t(LABEL_SSDP_DISCOVERY), ssdp_discovery) }
                    { config_field_bool!(&form_state.form, translate.t(LABEL_PROPRIETARY_DISCOVERY), proprietary_discovery) }
                </>
                }
              }
              }
            </div>
            {html_if!(edit_mode, {
                <div class="tp__hdhomerun-config-view__form-action">
                    <TextButton class="primary" name="add_hdhomerun_device" title={ translate.t("LABEL.ADD_DEVICE")} onclick={handle_add_device}></TextButton>
                </div>
            })}
            <div class="tp__hdhomerun-config-view__body tp__config-view-page__body">
              {render_devices(&form_state.form.devices)}
            </div>
        </div>
    }
}
