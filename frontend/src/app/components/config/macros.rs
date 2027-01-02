#[macro_export]
macro_rules! config_field_optional {
    ($config:expr, $label:expr, $field:ident) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$crate::app::components::dto_field_id(&$config, stringify!($field))}
                />
                <span class="tp__form-field__value">
                {
                    match $config.$field.as_ref() {
                        Some(value) => html! { &value },
                        None => Html::default(),
                    }
                 }
                </span>
            </div>
        }
    };
    ($config:expr, $label:expr, $field:ident, $hint:expr) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$crate::app::components::dto_field_id(&$config, stringify!($field))}
                    hint_key={$hint}
                />
                <span class="tp__form-field__value">
                {
                    match $config.$field.as_ref() {
                        Some(value) => html! { &value },
                        None => Html::default(),
                    }
                 }
                </span>
            </div>
        }
    };
}

#[macro_export]
macro_rules! config_field_optional_hide {
    ($config:expr, $label:expr, $field:ident) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$crate::app::components::dto_field_id(&$config, stringify!($field))}
                />
                <span class="tp__form-field__value">
                    <$crate::app::components::HideContent content={$config.$field.as_ref().map_or_else(String::new, |content| content.clone())}></$crate::app::components::HideContent>
                </span>
            </div>
        }
    };
}

#[macro_export]
macro_rules! config_field_hide {
    ($config:expr, $label:expr, $field:ident) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$crate::app::components::dto_field_id(&$config, stringify!($field))}
                />
                <span class="tp__form-field__value">
                    <$crate::app::components::HideContent content={$config.$field.clone()}></$crate::app::components::HideContent>
                </span>
            </div>
        }
    };
}

#[macro_export]
macro_rules! config_field_bool {
    ($config:expr, $label:expr, $field:ident) => {
$crate::config_field_bool!(@inner $config, $label, $field, Option::<String>::None)
    };
    ($config:expr, $label:expr, $field:ident, $hint:expr) => {
$crate::config_field_bool!(@inner $config, $label, $field, $hint)
    };
    (@inner $config:expr, $label:expr, $field:ident, $hint:expr) => {
        html! {
            <div class="tp__form-field tp__form-field__bool">
                <$crate::app::components::ToggleSwitch value={$config.$field} readonly={true} />
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$crate::app::components::dto_field_id(&$config, stringify!($field))}
                    hint_key={$hint}
                />
            </div>
        }
    };
}

#[macro_export]
macro_rules! config_field_bool_empty {
    ($label:expr, $field_id:expr) => {
        html! {
            <div class="tp__form-field tp__form-field__bool">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$field_id.to_string()}
                />
                <$crate::app::components::ToggleSwitch value={false} readonly={true} />
            </div>
        }
    };
    ($label:expr) => {
        html! {
            <div class="tp__form-field tp__form-field__bool">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$label.to_string()}
                />
                <$crate::app::components::ToggleSwitch value={false} readonly={true} />
            </div>
        }
    };
}

#[macro_export]
macro_rules! config_field {
    ($config:expr, $label:expr, $field:ident) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$crate::app::components::dto_field_id(&$config, stringify!($field))}
                />
                <span class="tp__form-field__value">{$config.$field.to_string()}</span>
            </div>
        }
    };
    ($config:expr, $label:expr, $field:ident, $hint:expr) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$crate::app::components::dto_field_id(&$config, stringify!($field))}
                    hint_key={$hint}
                />
                <span class="tp__form-field__value">{$config.$field.to_string()}</span>
            </div>
        }
    };
}

#[macro_export]
macro_rules! config_field_child {
    ($label:expr,  $field_id:expr, $body:block) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$field_id.to_string()}
                />
                { $body }
            </div>
        }
    };
    ($label:expr, $field_id:expr, $hint:expr, $body:block) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$field_id.to_string()}
                    hint_key={$hint}
                />
                { $body }
            </div>
        }
    };
    ($label:expr, $body:block) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$label.to_string()}
                />
                { $body }
            </div>
        }
    };
}

#[macro_export]
macro_rules! config_field_tags {
    ($config:expr, $label:expr, $field:ident, $field_id:expr) => {
        $crate::config_field_child!($label, $field_id, {
            html! {
                <div class="tp__config-view__tags">
                    {
                        if $config.$field.is_empty() {
                            html! {}
                        } else {
                            html! { for t in $config.$field.iter() { <$crate::app::components::Chip label={t.clone()} /> } }
                        }
                    }
                </div>
            }
        })
    };
}

#[macro_export]
macro_rules! config_field_empty {
    ($label:expr, $field_id:expr) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$field_id.to_string()}
                />
                <span class="tp__form-field__value"></span>
            </div>
        }
    };
    ($label:expr) => {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$label.to_string()}
                />
                <span class="tp__form-field__value"></span>
            </div>
        }
    };
}

pub trait HasFormData {
    type Data;
    fn data(&self) -> &Self::Data;
    fn modified(&self) -> bool;
}

#[macro_export]
macro_rules! edit_field_text_option {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
$crate::edit_field_text_option!(@inner $instance, $label, $field, $action, false, Option::<String>::None)
    };
    ($instance:expr, $label:expr, $field:ident, $action:path, $hidden:expr) => {
$crate::edit_field_text_option!(@inner $instance, $label, $field, $action, $hidden, Option::<String>::None)
    };
    ($instance:expr, $label:expr, $field:ident, $action:path, $hidden:expr, $hint:expr) => {
$crate::edit_field_text_option!(@inner $instance, $label, $field, $action, $hidden, $hint)
    };
    (@inner $instance:expr, $label:expr, $field:ident, $action:path, $hidden:expr, $hint:expr) => {{
        let instance = $instance.clone();
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::input::Input
                    label={$label}
                    hidden={$hidden}
                    name={stringify!($field)}
                    field_id={Some($crate::app::components::dto_field_id(&instance.form, stringify!($field)))}
                    autocomplete={true}
                    hint_key={$hint}
                    value={instance.form.$field.as_ref().map_or_else(String::new, |v|v.to_string())}
                    on_change={Callback::from(move |value: String| {
                        instance.dispatch($action(if value.is_empty() {
                            None
                        } else {
                            Some(value)
                        }));
                    })}
                />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_byte_size_option {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
$crate::edit_field_byte_size_option!(@inner $instance, $label, $field, $action, false)
    };
    ($instance:expr, $label:expr, $field:ident, $action:path, $hidden:expr) => {
$crate::edit_field_byte_size_option!(@inner $instance, $label, $field, $action, $hidden)
    };
    (@inner $instance:expr, $label:expr, $field:ident, $action:path, $hidden:expr) => {{
        let instance = $instance.clone();
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::input::Input
                    label={$label}
                    hidden={$hidden}
                    name={stringify!($field)}
                    field_id={Some($crate::app::components::dto_field_id(&instance.form, stringify!($field)))}
                    autocomplete={true}
                    value={instance.form.$field.as_ref().map_or_else(String::new, |v|v.to_string())}
                    on_change={Callback::from(move |value: String| {
                        instance.dispatch($action(if value.trim().is_empty() {
                            None
                        } else {
                            Some(shared::model::ByteSize::new(value.trim()))
                        }));
                    })}
                />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_textarea_option {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {{
        let instance = $instance.clone();
        html! {
            <div class="tp__form-field tp__form-field__textarea">
                <$crate::app::components::TextArea
                    label={$label}
                    name={stringify!($field)}
                    field_id={Some($crate::app::components::dto_field_id(&instance.form, stringify!($field)))}
                    value={instance.form.$field.as_ref().map_or_else(String::new, |v|v.to_string())}
                    on_change={Callback::from(move |value: String| {
                        instance.dispatch($action(if value.is_empty() {
                            None
                        } else {
                            Some(value)
                        }));
                    })}
                />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_text {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
$crate::edit_field_text!(@inner $instance, $label, $field, $action, false, Option::<String>::None)
    };
    ($instance:expr, $label:expr, $field:ident, $action:path,  $hidden:expr) => {
$crate::edit_field_text!(@inner $instance, $label, $field, $action, $hidden, Option::<String>::None)
    };
    ($instance:expr, $label:expr, $field:ident, $action:path,  $hidden:expr, $hint:expr) => {
$crate::edit_field_text!(@inner $instance, $label, $field, $action, $hidden, $hint)
    };
    (@inner $instance:expr, $label:expr, $field:ident, $action:path, $hidden:expr, $hint:expr) => {{
        let instance = $instance.clone();
        html! {
            <div class="tp__form-field tp__form-field__text">
                <$crate::app::components::input::Input
                    label={$label}
                    hidden={$hidden}
                    name={stringify!($field)}
                    field_id={Some($crate::app::components::dto_field_id(&instance.form, stringify!($field)))}
                    autocomplete={true}
                    hint_key={$hint}
                    value={instance.form.$field.to_string()}
                    on_change={Callback::from(move |value: String| {
                        instance.dispatch($action(value.into()));
                    })}
                />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_bool {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
$crate::edit_field_bool!(@inner $instance, $label, $field, $action, Option::<String>::None)
    };
    ($instance:expr, $label:expr, $field:ident, $action:path, $hint:expr) => {
$crate::edit_field_bool!(@inner $instance, $label, $field, $action, $hint)
    };
    (@inner $instance:expr, $label:expr, $field:ident, $action:path, $hint:expr) => {{
        let instance = $instance.clone();
        let field_id = $crate::app::components::dto_field_id(&instance.form, stringify!($field));
        let instance_on_change = instance.clone();
        html! {
            <div class="tp__form-field tp__form-field__bool">
                <$crate::app::components::ToggleSwitch
                     value={instance.form.$field}
                     readonly={false}
                     on_change={Callback::from(move |value| instance_on_change.dispatch($action(value)))} />
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={field_id}
                    hint_key={$hint}
                />
            </div>
        }
    }};
}

#[doc(hidden)]
pub fn resolve_number_input<T: TryFrom<i64>>(value: Option<i64>, empty_value: Option<T>) -> Option<T> {
    match value {
        Some(value) => T::try_from(value).ok(),
        None => empty_value,
    }
}

#[doc(hidden)]
pub fn resolve_option_number_input<T: TryFrom<i64>>(value: Option<i64>) -> Option<Option<T>> {
    match value {
        Some(value) => T::try_from(value).ok().map(Some),
        None => Some(None),
    }
}

#[doc(hidden)]
pub fn resolve_u64_input(value: Option<u64>, empty_value: Option<u64>) -> Option<u64> { value.or(empty_value) }

#[doc(hidden)]
pub fn resolve_usize_input(value: Option<u64>, empty_value: Option<usize>) -> Option<usize> {
    match value {
        Some(value) => usize::try_from(value).ok(),
        None => empty_value,
    }
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn number_field_i64_props(
    label: Option<String>,
    name: &'static str,
    field_id: String,
    value: Option<i64>,
    min_i64: Option<i64>,
    max_i64: Option<i64>,
    allow_empty_i64: bool,
    on_change: yew::Callback<Option<i64>>,
) -> crate::app::components::number_input::NumberInputProps {
    crate::app::components::number_input::NumberInputProps {
        name: name.to_string(),
        field_id: Some(field_id),
        label,
        hint_key: None,
        value,
        float_value: None,
        on_change,
        on_change_float: None,
        placeholder: String::new(),
        min_i64,
        max_i64,
        allow_empty_i64,
        allow_intermediate_i64: false,
        u64_value: None,
        on_change_u64: None,
        min_u64: None,
        max_u64: None,
        allow_empty_u64: false,
        on_invalid_u64: None,
        readonly: false,
    }
}

#[doc(hidden)]
pub fn number_field_u64_props(
    label: Option<String>,
    name: &'static str,
    field_id: String,
    u64_value: Option<u64>,
    max_u64: Option<u64>,
    allow_empty_u64: bool,
    on_change_u64: yew::Callback<Option<u64>>,
) -> crate::app::components::number_input::NumberInputProps {
    crate::app::components::number_input::NumberInputProps {
        name: name.to_string(),
        field_id: Some(field_id),
        label,
        hint_key: None,
        value: None,
        float_value: None,
        on_change: yew::Callback::noop(),
        on_change_float: None,
        placeholder: String::new(),
        min_i64: None,
        max_i64: None,
        allow_empty_i64: false,
        allow_intermediate_i64: false,
        u64_value,
        on_change_u64: Some(on_change_u64),
        min_u64: None,
        max_u64,
        allow_empty_u64,
        on_invalid_u64: None,
        readonly: false,
    }
}

#[macro_export]
macro_rules! edit_field_number {
    (@i64_field $instance:expr, $label:expr, $field:ident, $action:path, $ty:ty, $empty:expr, $min:expr, $max:expr, $allow_empty:expr) => {
        $crate::edit_field_number!(
            @i64_field_hint $instance, $label, $field, $action, $ty, $empty, $min, $max, $allow_empty, Option::<String>::None
        )
    };
    (@i64_field_hint $instance:expr, $label:expr, $field:ident, $action:path, $ty:ty, $empty:expr, $min:expr, $max:expr, $allow_empty:expr, $hint:expr) => {{
        let instance = $instance.clone();
        let mut props = $crate::app::components::config::number_field_i64_props(
            yew::html::IntoPropValue::into_prop_value($label),
            stringify!($field),
            $crate::app::components::dto_field_id(&instance.form, stringify!($field)),
            Some(i64::from(instance.form.$field)),
            $min,
            $max,
            $allow_empty,
            Callback::from(move |value: Option<i64>| {
                if let Some(val) = $crate::app::components::config::resolve_number_input::<$ty>(value, $empty) {
                    instance.dispatch($action(val));
                }
            }),
        );
        props.hint_key = $hint;
        html! {
            <div class="tp__form-field tp__form-field__number">
                <$crate::app::components::number_input::NumberInput ..props />
            </div>
        }
    }};
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
        $crate::edit_field_number_u32!($instance, $label, $field, $action)
    };
}

#[macro_export]
macro_rules! edit_field_number_u8 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
        $crate::edit_field_number!(
            @i64_field $instance, $label, $field, $action,
            u8, Some(0), Some(0), Some(i64::from(u8::MAX)), true
        )
    };
    ($instance:expr, $label:expr, $field:ident, $action:path, $hint:expr) => {
        $crate::edit_field_number!(
            @i64_field_hint $instance, $label, $field, $action,
            u8, Some(0), Some(0), Some(i64::from(u8::MAX)), true, $hint
        )
    };
}

#[macro_export]
macro_rules! edit_field_number_f64 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {{
        let instance = $instance.clone();
        html! {
            <div class="tp__form-field tp__form-field__number">
                <$crate::app::components::number_input::NumberInput
                    label={$label}
                    name={stringify!($field)}
                    field_id={Some($crate::app::components::dto_field_id(&instance.form, stringify!($field)))}
                    float_value={Some(instance.form.$field)}
                    on_change_float={Some({
                        let instance = instance.clone();
                        Callback::from(move |value: Option<f64>| {
                            if let Some(value) = value {
                                if value.is_finite() {
                                    instance.dispatch($action(value));
                                }
                            }
                        })
                    })}
                />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_number_u16 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
        $crate::edit_field_number!(
            @i64_field $instance, $label, $field, $action,
            u16, Some(0), Some(0), Some(i64::from(u16::MAX)), true
        )
    };
    ($instance:expr, $label:expr, $field:ident, $action:path, $hint:expr) => {
        $crate::edit_field_number!(
            @i64_field_hint $instance, $label, $field, $action,
            u16, Some(0), Some(0), Some(i64::from(u16::MAX)), true, $hint
        )
    };
}

#[macro_export]
macro_rules! edit_field_number_i8 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
        $crate::edit_field_number!(
            @i64_field $instance, $label, $field, $action,
            i8, None, Some(i64::from(i8::MIN)), Some(i64::from(i8::MAX)), false
        )
    };
}

#[macro_export]
macro_rules! edit_field_number_i16 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
        $crate::edit_field_number!(
            @i64_field $instance, $label, $field, $action,
            i16, Some(0), Some(i64::from(i16::MIN)), Some(i64::from(i16::MAX)), true
        )
    };
}

#[macro_export]
macro_rules! edit_field_number_u32 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
        $crate::edit_field_number!(
            @i64_field $instance, $label, $field, $action,
            u32, Some(0), Some(0), Some(i64::from(u32::MAX)), true
        )
    };
}

#[macro_export]
macro_rules! edit_field_number_u64 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {{
        let instance = $instance.clone();
        let props = $crate::app::components::config::number_field_u64_props(
            yew::html::IntoPropValue::into_prop_value($label),
            stringify!($field),
            $crate::app::components::dto_field_id(&instance.form, stringify!($field)),
            Some(instance.form.$field),
            None,
            true,
            Callback::from(move |value: Option<u64>| {
                if let Some(val) = $crate::app::components::config::resolve_u64_input(value, Some(0)) {
                    instance.dispatch($action(val));
                }
            }),
        );
        html! {
            <div class="tp__form-field tp__form-field__number">
                <$crate::app::components::number_input::NumberInput ..props />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_number_usize {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {
        $crate::edit_field_number_usize!($instance, $label, $field, $action, Option::<String>::None)
    };
    ($instance:expr, $label:expr, $field:ident, $action:path, $hint:expr) => {{
        let instance = $instance.clone();
        let mut props = $crate::app::components::config::number_field_u64_props(
            yew::html::IntoPropValue::into_prop_value($label),
            stringify!($field),
            $crate::app::components::dto_field_id(&instance.form, stringify!($field)),
            Some(instance.form.$field as u64),
            Some(usize::MAX as u64),
            true,
            Callback::from(move |value: Option<u64>| {
                if let Some(val) = $crate::app::components::config::resolve_usize_input(value, Some(0)) {
                    instance.dispatch($action(val));
                }
            }),
        );
        props.hint_key = $hint;
        html! {
            <div class="tp__form-field tp__form-field__number">
                <$crate::app::components::number_input::NumberInput ..props />
            </div>
        }
    }};
}

/// Like `edit_field_number_usize!`, but empty or non-numeric input is rolled back by the input
/// instead of storing `0`.
#[macro_export]
macro_rules! edit_field_number_usize_strict {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {{
        let instance = $instance.clone();
        let props = $crate::app::components::config::number_field_u64_props(
            yew::html::IntoPropValue::into_prop_value($label),
            stringify!($field),
            $crate::app::components::dto_field_id(&instance.form, stringify!($field)),
            Some(instance.form.$field as u64),
            Some(usize::MAX as u64),
            false,
            Callback::from(move |value: Option<u64>| {
                if let Some(val) = $crate::app::components::config::resolve_usize_input(value, None) {
                    instance.dispatch($action(val));
                }
            }),
        );
        html! {
            <div class="tp__form-field tp__form-field__number">
                <$crate::app::components::number_input::NumberInput ..props />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_number_option_u32 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {{
        let instance = $instance.clone();
        let props = $crate::app::components::config::number_field_i64_props(
            yew::html::IntoPropValue::into_prop_value($label),
            stringify!($field),
            $crate::app::components::dto_field_id(&instance.form, stringify!($field)),
            instance.form.$field.map(i64::from),
            Some(0),
            Some(i64::from(u32::MAX)),
            true,
            Callback::from(move |value: Option<i64>| {
                if let Some(val) = $crate::app::components::config::resolve_option_number_input::<u32>(value) {
                    instance.dispatch($action(val));
                }
            }),
        );
        html! {
            <div class="tp__form-field tp__form-field__number">
                <$crate::app::components::number_input::NumberInput ..props />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_number_option_u64 {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {{
        let instance = $instance.clone();
        let props = $crate::app::components::config::number_field_u64_props(
            yew::html::IntoPropValue::into_prop_value($label),
            stringify!($field),
            $crate::app::components::dto_field_id(&instance.form, stringify!($field)),
            instance.form.$field,
            None,
            true,
            Callback::from(move |value: Option<u64>| {
                instance.dispatch($action(value));
            }),
        );
        html! {
            <div class="tp__form-field tp__form-field__number">
                <$crate::app::components::number_input::NumberInput ..props />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_date {
    ($instance:expr, $label:expr, $field:ident, $action:path) => {{
        let instance = $instance.clone();
        html! {
            <div class="tp__form-field tp__form-field__date">
                <$crate::app::components::date_input::DateInput
                    label={$label}
                    name={stringify!($field)}
                    field_id={Some($crate::app::components::dto_field_id(&instance.form, stringify!($field)))}
                    value={instance.form.$field.clone()}
                    on_change={Callback::from(move |value: Option<i64>| {
                        instance.dispatch($action(value));
                    })}
                />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_exp_date {
    ($instance:expr, $label:expr, $field:ident, $action:path, $tool_action:expr) => {{
        let instance = $instance.clone();

        html! {
            <div class="tp__form-field tp__form-field__date">
                <$crate::app::components::DateInputAction
                    label={$label}
                    name={stringify!($field)}
                    field_id={Some($crate::app::components::dto_field_id(&instance.form, stringify!($field)))}
                    value={instance.form.$field.clone()}
                    on_change={Callback::from(move |value: Option<i64>| {
                        instance.dispatch($action(value));
                    })}
                    tool_action={$tool_action}
                />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_list {
    ($instance:expr, $label:expr, $field:ident, $action:path, $placeholder:expr) => {{
        let field_id = $crate::app::components::dto_field_id(&$instance.form, stringify!($field));
        $crate::edit_field_list!($instance, $label, $field, $action, $placeholder, field_id)
    }};
    ($instance:expr, $label:expr, $field:ident, $action:path, $placeholder:expr, $field_id:expr) => {{
        let instance = $instance.clone();
        let tag_list = instance
            .form
            .$field
            .iter()
            .map(|s| std::rc::Rc::new($crate::app::components::Tag { label: s.clone(), class: None }))
            .collect::<Vec<std::rc::Rc<$crate::app::components::Tag>>>();
        html! {
            <div class="tp__form-field tp__form-field__list">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$field_id.to_string()}
                />
                <$crate::app::components::TagList
                     tags={tag_list}
                     placeholder={$placeholder}
                     readonly={false}
                     on_change={Callback::from(move |value: Vec<std::rc::Rc<$crate::app::components::Tag>>| {
                        let list = value.iter().map(|t| t.label.clone()).collect();
                        instance.dispatch($action(list));
                     })}/>
            </div>
        }
    }};
}

#[macro_export]
macro_rules! edit_field_list_option {
    ($instance:expr, $label:expr, $field:ident, $action:path, $placeholder:expr) => {{
        let instance = $instance.clone();
        let tag_list = instance.form.$field.as_ref().map_or_else(Vec::new, |f| {
            f.iter()
                .map(|s| std::rc::Rc::new($crate::app::components::Tag { label: s.clone(), class: None }))
                .collect::<Vec<std::rc::Rc<$crate::app::components::Tag>>>()
        });
        html! {
            <div class="tp__form-field tp__form-field__list">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$crate::app::components::dto_field_id(&instance.form, stringify!($field))}
                />
                <$crate::app::components::TagList
                     tags={tag_list}
                     placeholder={$placeholder}
                     readonly={false}
                     on_change={Callback::from(move |value: Vec< std::rc::Rc<$crate::app::components::Tag>>| {
                        let list: Vec<String> = value.iter().map(|t| t.label.clone()).collect();
                        if list.is_empty() {
                            instance.dispatch($action(None));
                        } else {
                            instance.dispatch($action(Some(list)));
                        }
                     })}/>
            </div>
        }
    }};
    ($state:expr, $label:expr, $field_id:expr, $placeholder:expr, $create_tag:expr) => {{
        let state = $state.clone();
        let create_tag = $create_tag.clone();
        html! {
            <div class="tp__form-field tp__form-field__list">
                <$crate::app::components::FieldLabel
                    label={$label.to_string()}
                    field_id={$field_id.to_string()}
                />
                <$crate::app::components::TagList
                    tags={(*state).clone()}
                    placeholder={$placeholder}
                    readonly={false}
                    create_tag={create_tag}
                    on_change={Callback::from(move |value: Vec<std::rc::Rc<$crate::app::components::Tag>>| {
                        state.set(value);
                    })}
                />
            </div>
        }
    }};
}

#[macro_export]
macro_rules! generate_form_reducer {
    (
        state: $state_name:ident { $data_field:ident: $data_type:ty },
        action_name: $action_name:ident,
        fields {
            $($set_name:ident => $field_name:ident : $field_type:ty),* $(,)?
        }
    ) => {
        #[derive(Debug, Clone, PartialEq)]
        pub struct $state_name {
            pub $data_field: $data_type,
            modified: bool,
        }

        impl $state_name {
            #[allow(dead_code)]
            pub fn modified(&self) -> bool {
                self.modified
            }
        }

        #[allow(clippy::large_enum_variant)]
        #[derive(Clone)]
        pub enum $action_name {
            $(
                $set_name($field_type),
            )*
            #[allow(dead_code)]
            SetAll($data_type),
            /// Replace the data without claiming it came from a reload.
            ///
            /// `SetAll` means "this is the saved state" and clears
            /// `modified`. A parent absorbing an edit a child component
            /// already reported needs the opposite, or the edit is
            /// forgotten the moment it crosses the boundary.
            #[allow(dead_code)]
            SetAllEdited($data_type),
        }

        impl yew::prelude::Reducible for $state_name {
            type Action = $action_name;

            fn reduce(self: std::rc::Rc<Self>, action: Self::Action) -> std::rc::Rc<Self> {
                let mut modified = self.modified;
                let new_data = match action {
                    $(
                        $action_name::$set_name(v) => {
                            let mut new_data = self.$data_field.clone();
                            new_data.$field_name = v.into();
                            if new_data != self.$data_field { modified = true; }
                            new_data
                        },
                    )*
                    $action_name::SetAll(v) => {
                        modified = false;
                        v
                    },
                    $action_name::SetAllEdited(v) => {
                        modified = true;
                        v
                    },
                };
                $state_name { $data_field: new_data, modified }.into()
            }
        }

        impl $crate::app::components::config::HasFormData for $state_name {
            type Data = $data_type;

            fn data(&self) -> &Self::Data {
                &self.$data_field
            }

            fn modified(&self) -> bool {
                self.modified
            }
        }
    };
}

#[macro_export]
macro_rules! use_default_form_reducer {
    ($state_name:ident { $data_field:ident: $value:expr }) => {
        use_reducer(|| $state_name { $data_field: $value, modified: false })
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_macro_helpers_keep_existing_value_on_conversion_error() {
        assert_eq!(resolve_number_input::<u32>(Some(42), Some(0)), Some(42));
        assert_eq!(resolve_number_input::<u32>(Some(4_294_967_296), Some(0)), None);
        assert_eq!(resolve_number_input::<u32>(Some(-1), Some(0)), None);
        assert_eq!(resolve_number_input::<u32>(None, Some(0)), Some(0));

        assert_eq!(resolve_number_input::<i8>(Some(10), None), Some(10));
        assert_eq!(resolve_number_input::<i8>(Some(200), None), None);
        assert_eq!(resolve_number_input::<i8>(None, None), None);
        assert_eq!(resolve_number_input::<i16>(Some(40_000), Some(0)), None);
        assert_eq!(resolve_number_input::<i16>(None, Some(0)), Some(0));
        assert_eq!(resolve_number_input::<u64>(Some(-5), Some(0)), None);
        assert_eq!(resolve_number_input::<u64>(None, Some(0)), Some(0));

        assert_eq!(resolve_option_number_input::<u32>(Some(7)), Some(Some(7)));
        assert_eq!(resolve_option_number_input::<u32>(Some(4_294_967_296)), None);
        assert_eq!(resolve_option_number_input::<u32>(None), Some(None));
        assert_eq!(resolve_option_number_input::<u64>(Some(-1)), None);
        assert_eq!(resolve_option_number_input::<u64>(None), Some(None));
    }

    #[test]
    fn number_macro_helpers_enforce_bounds_and_restore_invalid_inputs() {
        use crate::app::components::number_input::{
            decide_i64_input, parse_unsigned_input, I64InputDecision, UnsignedInputError,
        };

        // Simulated u16 port field: out-of-range 70000 restores instead of storing 0; empty stores 0.
        let dispatched_u16 = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u16>::new()));
        let u16_props = number_field_i64_props(
            Some("Port".to_string()),
            "port",
            "API.PORT".to_string(),
            Some(8080),
            Some(0),
            Some(i64::from(u16::MAX)),
            true,
            {
                let dispatched = std::rc::Rc::clone(&dispatched_u16);
                yew::Callback::from(move |value: Option<i64>| {
                    if let Some(val) = resolve_number_input::<u16>(value, Some(0)) {
                        dispatched.borrow_mut().push(val);
                    }
                })
            },
        );
        assert_eq!(
            decide_i64_input("70000", u16_props.allow_empty_i64, false, u16_props.min_i64, u16_props.max_i64),
            I64InputDecision::Restore
        );
        assert_eq!(
            decide_i64_input("abc", u16_props.allow_empty_i64, false, u16_props.min_i64, u16_props.max_i64),
            I64InputDecision::Restore
        );
        assert_eq!(
            decide_i64_input("", u16_props.allow_empty_i64, false, u16_props.min_i64, u16_props.max_i64),
            I64InputDecision::Emit(None)
        );
        u16_props.on_change.emit(None);
        u16_props.on_change.emit(Some(9090));
        assert_eq!(*dispatched_u16.borrow(), vec![0, 9090]);

        // Simulated u8 field: 300 and -1 hit Restore instead of dispatching 0.
        assert_eq!(decide_i64_input("300", true, false, Some(0), Some(i64::from(u8::MAX))), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("-1", true, false, Some(0), Some(i64::from(u8::MAX))), I64InputDecision::Restore);

        // Simulated i8 priority field: 200, -129, and empty "" all hit Restore.
        let dispatched_i8 = std::rc::Rc::new(std::cell::RefCell::new(Vec::<i8>::new()));
        let i8_props = number_field_i64_props(
            Some("Priority".to_string()),
            "priority",
            "USER.PRIORITY".to_string(),
            Some(7),
            Some(i64::from(i8::MIN)),
            Some(i64::from(i8::MAX)),
            false,
            {
                let dispatched = std::rc::Rc::clone(&dispatched_i8);
                yew::Callback::from(move |value: Option<i64>| {
                    if let Some(val) = resolve_number_input::<i8>(value, None) {
                        dispatched.borrow_mut().push(val);
                    }
                })
            },
        );
        for raw in ["200", "-129", "", "abc"] {
            assert_eq!(
                decide_i64_input(raw, i8_props.allow_empty_i64, false, i8_props.min_i64, i8_props.max_i64),
                I64InputDecision::Restore,
                "i8 must restore on {raw:?}"
            );
        }
        // A lone minus starts a negative priority: keep it as an
        // intermediate keystroke, then -5 emits as a valid i8.
        assert_eq!(
            decide_i64_input("-", i8_props.allow_empty_i64, false, i8_props.min_i64, i8_props.max_i64),
            I64InputDecision::Intermediate
        );
        assert_eq!(
            decide_i64_input("-5", i8_props.allow_empty_i64, false, i8_props.min_i64, i8_props.max_i64),
            I64InputDecision::Emit(Some(-5))
        );
        i8_props.on_change.emit(Some(-5));
        assert_eq!(*dispatched_i8.borrow(), vec![-5]);

        // Simulated i16 and u32 fields: out-of-bounds hits Restore.
        assert_eq!(
            decide_i64_input("40000", true, false, Some(i64::from(i16::MIN)), Some(i64::from(i16::MAX))),
            I64InputDecision::Restore
        );
        assert_eq!(
            decide_i64_input("4294967296", true, false, Some(0), Some(i64::from(u32::MAX))),
            I64InputDecision::Restore
        );

        // Simulated u64 and Option<u64> fields: overflow and negative hit Restore, u64::MAX succeeds.
        assert_eq!(
            parse_unsigned_input("18446744073709551616", true, None, None),
            Err(UnsignedInputError::SyntaxOrOverflow)
        );
        assert_eq!(parse_unsigned_input("-1", true, None, None), Err(UnsignedInputError::SyntaxOrOverflow));
        assert_eq!(parse_unsigned_input("18446744073709551615", true, None, None), Ok(Some(u64::MAX)));
        assert_eq!(parse_unsigned_input("", true, None, None), Ok(None));
        assert_eq!(resolve_u64_input(None, Some(0)), Some(0));
        assert_eq!(resolve_u64_input(Some(u64::MAX), Some(0)), Some(u64::MAX));

        // Simulated usize field: bounded by usize::MAX, empty -> 0 (or Restore in strict mode).
        assert_eq!(resolve_usize_input(None, Some(0)), Some(0));
        assert_eq!(resolve_usize_input(None, None), None);
        assert_eq!(
            parse_unsigned_input("", false, None, Some(usize::MAX as u64)),
            Err(UnsignedInputError::SyntaxOrOverflow)
        );
    }
}
