//! `#[derive(SettingsSection)]`; attribute keys are documented in `docs/development/adding-settings.md`.

use proc_macro::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Fields, LitInt, LitStr};

#[proc_macro_derive(SettingsSection, attributes(setting_section, setting))]
pub fn derive_settings_section(input: TokenStream) -> TokenStream {
    let input = syn::parse_macro_input!(input as DeriveInput);
    match expand(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

struct SectionMeta {
    name: String,
    category: String,
    repo_default: proc_macro2::TokenStream,
}

fn expand(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let ident = &input.ident;
    let section = parse_section_meta(&input)?;
    let section_name = &section.name;
    let default_category = &section.category;

    let fields = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(named) => &named.named,
            _ => {
                return Err(syn::Error::new_spanned(
                    ident,
                    "SettingsSection requires named fields",
                ))
            }
        },
        _ => {
            return Err(syn::Error::new_spanned(
                ident,
                "SettingsSection can only derive on structs",
            ))
        }
    };

    let mut descriptors = Vec::new();
    for field in fields {
        let field_ident = field.ident.as_ref().expect("named field");
        let field_name = field_ident.to_string();
        let attrs = parse_field_attrs(field, &field_name)?;
        if attrs.skip {
            continue;
        }
        let widget = build_widget(field, &attrs)?;
        let widget = if attrs.widget.as_deref() == Some("select") {
            quote!({
                let widget = #widget;
                #[cfg(test)]
                crate::session::config::settings_schema::assert_select_options(
                    &defaults.#field_ident,
                    &widget,
                    concat!(#section_name, ".", #field_name),
                );
                widget
            })
        } else {
            widget
        };
        let web = build_web(field, &attrs)?;
        let repo = build_repo_policy(field, &attrs, &section.repo_default)?;
        let validation = build_validation(field, &attrs)?;
        let overridable = !attrs.global_only;
        let advanced = attrs.advanced;
        let tui_only = attrs.tui_only;
        let web_only = attrs.web_only;
        let restart = attrs.restart;
        if tui_only && web_only {
            return Err(syn::Error::new_spanned(
                field,
                "a setting cannot be both `tui_only` and `web_only`",
            ));
        }
        // Only the global writer applies add/remove.
        if attrs.validate.as_deref() == Some("string_set") && overridable {
            return Err(syn::Error::new_spanned(
                field,
                "`string_set` needs `global_only`",
            ));
        }
        let label = attrs.label.unwrap_or_else(|| humanize(&field_name));
        let description = attrs
            .desc
            .or_else(|| doc_comment(field))
            .unwrap_or_default();
        let category = attrs.category.unwrap_or_else(|| default_category.clone());
        let summary = match attrs.summary {
            Some(text) => quote!(::core::option::Option::Some(#text.to_string())),
            None => quote!(::core::option::Option::None),
        };

        let platforms = attrs
            .platforms
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .filter(|p| !p.is_empty())
            .map(|p| match p.trim() {
                "macos" => Ok(quote!(Platform::Macos)),
                "linux" => Ok(quote!(Platform::Linux)),
                other => Err(syn::Error::new_spanned(
                    field,
                    format!("unknown platform `{other}` (expected \"macos\" or \"linux\")"),
                )),
            })
            .collect::<syn::Result<Vec<_>>>()?;

        let web_tab = match attrs.web_tab {
            Some(tab) => quote!(::core::option::Option::Some(#tab.to_string())),
            None => quote!(::core::option::Option::None),
        };

        descriptors.push(quote! {
            FieldDescriptor {
                section: #section_name.to_string(),
                field: #field_name.to_string(),
                category: #category.to_string(),
                label: #label.to_string(),
                description: #description.to_string(),
                summary: #summary,
                web_tab: #web_tab,
                widget: #widget,
                web_write: #web,
                repo_policy: #repo,
                profile_overridable: #overridable,
                validation: #validation,
                advanced: #advanced,
                tui_only: #tui_only,
                web_only: #web_only,
                restart: #restart,
                platforms: ::std::vec![#(#platforms),*],
                default: ::serde_json::to_value(&defaults.#field_ident).ok(),
                per_project: false,
            }
        });
    }

    Ok(quote! {
        impl #ident {
            pub fn settings_descriptors() -> ::std::vec::Vec<crate::session::config::settings_schema::FieldDescriptor> {
                use crate::session::config::settings_schema::{
                    FieldDescriptor, WidgetKind, WebWritePolicy, RepoPolicy, ValidationKind, SelectOption, Platform,
                };
                let defaults = <Self as ::core::default::Default>::default();
                ::std::vec![ #(#descriptors),* ]
            }
        }
    })
}

fn parse_section_meta(input: &DeriveInput) -> syn::Result<SectionMeta> {
    let mut name = None;
    let mut category = None;
    let mut repo_default = None;
    for attr in &input.attrs {
        if !attr.path().is_ident("setting_section") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                name = Some(meta.value()?.parse::<LitStr>()?.value());
            } else if meta.path.is_ident("category") {
                category = Some(meta.value()?.parse::<LitStr>()?.value());
            } else if meta.path.is_ident("repo_default") {
                repo_default = Some(meta.value()?.parse::<LitStr>()?);
            } else {
                return Err(meta.error("unknown setting_section key"));
            }
            Ok(())
        })?;
    }
    let repo_default = match repo_default {
        None => quote!(RepoPolicy::Allow),
        Some(lit) => match lit.value().as_str() {
            "allow" => quote!(RepoPolicy::Allow),
            "deny" => quote!(RepoPolicy::Deny),
            other => {
                return Err(syn::Error::new_spanned(
                    lit,
                    format!("unknown repo_default `{other}` (expected \"allow\" or \"deny\")"),
                ))
            }
        },
    };
    let name = name.ok_or_else(|| {
        syn::Error::new_spanned(input, "missing #[setting_section(name = \"...\")]")
    })?;
    let category = category.ok_or_else(|| {
        syn::Error::new_spanned(input, "missing #[setting_section(category = \"...\")]")
    })?;
    Ok(SectionMeta {
        name,
        category,
        repo_default,
    })
}

#[derive(Default)]
struct FieldAttrs {
    skip: bool,
    global_only: bool,
    advanced: bool,
    tui_only: bool,
    web_only: bool,
    restart: bool,
    label: Option<String>,
    desc: Option<String>,
    summary: Option<String>,
    web_tab: Option<String>,
    category: Option<String>,
    widget: Option<String>,
    web: Option<String>,
    repo: Option<String>,
    validate: Option<String>,
    options: Option<String>,
    min: Option<i64>,
    max: Option<i64>,
    step: Option<i64>,
    multiline: bool,
    mono: bool,
    unit: Option<String>,
    zero: Option<String>,
    on_default: Option<i64>,
    platforms: Option<String>,
}

fn parse_field_attrs(field: &syn::Field, field_name: &str) -> syn::Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    let mut saw_setting = false;
    for attr in &field.attrs {
        if !attr.path().is_ident("setting") {
            continue;
        }
        saw_setting = true;
        attr.parse_nested_meta(|meta| {
            let key = meta
                .path
                .get_ident()
                .map(|i| i.to_string())
                .unwrap_or_default();
            match key.as_str() {
                "skip" => out.skip = true,
                "global_only" => out.global_only = true,
                "advanced" => out.advanced = true,
                "tui_only" => out.tui_only = true,
                "web_only" => out.web_only = true,
                "restart" => out.restart = true,
                "multiline" => out.multiline = true,
                "mono" => out.mono = true,
                "label" => out.label = Some(meta.value()?.parse::<LitStr>()?.value()),
                "desc" => out.desc = Some(meta.value()?.parse::<LitStr>()?.value()),
                "summary" => out.summary = Some(meta.value()?.parse::<LitStr>()?.value()),
                "web_tab" => out.web_tab = Some(meta.value()?.parse::<LitStr>()?.value()),
                "category" => out.category = Some(meta.value()?.parse::<LitStr>()?.value()),
                "widget" => out.widget = Some(meta.value()?.parse::<LitStr>()?.value()),
                "web" => out.web = Some(meta.value()?.parse::<LitStr>()?.value()),
                "repo" => out.repo = Some(meta.value()?.parse::<LitStr>()?.value()),
                "validate" => out.validate = Some(meta.value()?.parse::<LitStr>()?.value()),
                "options" => out.options = Some(meta.value()?.parse::<LitStr>()?.value()),
                "min" => out.min = Some(meta.value()?.parse::<LitInt>()?.base10_parse()?),
                "max" => out.max = Some(meta.value()?.parse::<LitInt>()?.base10_parse()?),
                "step" => out.step = Some(meta.value()?.parse::<LitInt>()?.base10_parse()?),
                "unit" => out.unit = Some(meta.value()?.parse::<LitStr>()?.value()),
                "zero" => out.zero = Some(meta.value()?.parse::<LitStr>()?.value()),
                "platforms" => out.platforms = Some(meta.value()?.parse::<LitStr>()?.value()),
                "on_default" => {
                    out.on_default = Some(meta.value()?.parse::<LitInt>()?.base10_parse()?)
                }
                other => return Err(meta.error(format!("unknown setting key `{other}`"))),
            }
            Ok(())
        })?;
    }
    if !saw_setting && !out.skip {
        return Err(syn::Error::new_spanned(
            field,
            format!("field `{field_name}` needs #[setting(...)] or #[setting(skip)]"),
        ));
    }
    Ok(out)
}

fn build_widget(field: &syn::Field, attrs: &FieldAttrs) -> syn::Result<proc_macro2::TokenStream> {
    let widget = attrs.widget.as_deref().ok_or_else(|| {
        syn::Error::new_spanned(field, "#[setting(widget = \"...\")] is required")
    })?;
    let multiline = attrs.multiline;
    let mono = attrs.mono;
    if widget != "number"
        && (attrs.unit.is_some() || attrs.zero.is_some() || attrs.on_default.is_some())
    {
        return Err(syn::Error::new_spanned(
            field,
            "`unit`, `zero` and `on_default` need `widget = \"number\"`",
        ));
    }
    let ts = match widget {
        "toggle" => quote!(WidgetKind::Toggle),
        "text" => quote!(WidgetKind::Text { multiline: #multiline, mono: #mono }),
        "optional_text" => quote!(WidgetKind::OptionalText { mono: #mono }),
        "list" => quote!(WidgetKind::List),
        "number" => {
            let min = opt_i64(attrs.min);
            let max = opt_i64(attrs.max);
            let unit = match attrs.unit.as_deref() {
                None => quote!(::core::option::Option::None),
                Some(u) => {
                    let variant = match u {
                        "seconds" => quote!(Seconds),
                        "minutes" => quote!(Minutes),
                        "mib" => quote!(Mib),
                        "percent" => quote!(Percent),
                        "columns" => quote!(Columns),
                        "rows" => quote!(Rows),
                        "events" => quote!(Events),
                        "tasks" => quote!(Tasks),
                        "sessions" => quote!(Sessions),
                        "files" => quote!(Files),
                        "lines" => quote!(Lines),
                        other => {
                            return Err(syn::Error::new_spanned(
                                field,
                                format!("unknown unit `{other}`"),
                            ))
                        }
                    };
                    quote!(::core::option::Option::Some(crate::session::config::settings_schema::NumberUnit::#variant))
                }
            };
            let zero = match attrs.zero.as_deref() {
                None => quote!(::core::option::Option::None),
                Some(z) => {
                    let variant = match z {
                        "off" => quote!(Off),
                        "unlimited" => quote!(Unlimited),
                        "forever" => quote!(Forever),
                        "default" => quote!(Default),
                        other => {
                            return Err(syn::Error::new_spanned(
                                field,
                                format!("unknown zero meaning `{other}`"),
                            ))
                        }
                    };
                    quote!(::core::option::Option::Some(crate::session::config::settings_schema::ZeroMeaning::#variant))
                }
            };
            if attrs.on_default.is_some() && attrs.zero.is_none() {
                return Err(syn::Error::new_spanned(field, "`on_default` needs `zero`"));
            }
            let on_default = opt_i64(attrs.on_default);
            quote!(WidgetKind::Number { min: #min, max: #max, unit: #unit, zero: #zero, on_default: #on_default })
        }
        "slider" => {
            let (min, max, step) = (attrs.min, attrs.max, attrs.step);
            let (min, max, step) = (
                min.ok_or_else(|| syn::Error::new_spanned(field, "slider needs min"))?,
                max.ok_or_else(|| syn::Error::new_spanned(field, "slider needs max"))?,
                step.unwrap_or(1),
            );
            if step <= 0 {
                return Err(syn::Error::new_spanned(field, "slider step must be > 0"));
            }
            if min > max {
                return Err(syn::Error::new_spanned(field, "slider min must be <= max"));
            }
            quote!(WidgetKind::Slider { min: #min, max: #max, step: #step })
        }
        "select" => {
            let raw = attrs.options.as_deref().ok_or_else(|| {
                syn::Error::new_spanned(field, "select needs options = \"v:Label,...\"")
            })?;
            let opts = parse_options(field, raw)?;
            quote!(WidgetKind::Select {
                options: ::std::vec![ #(#opts),* ]
            })
        }
        custom if custom.starts_with("custom:") => {
            let id = custom.trim_start_matches("custom:");
            quote!(WidgetKind::Custom { id: #id.to_string() })
        }
        other => {
            return Err(syn::Error::new_spanned(
                field,
                format!("unknown widget `{other}`"),
            ))
        }
    };
    Ok(ts)
}

fn parse_options(field: &syn::Field, raw: &str) -> syn::Result<Vec<proc_macro2::TokenStream>> {
    let mut out = Vec::new();
    for entry in raw.split(',') {
        let mut parts = entry.splitn(3, ':');
        let (Some(value), Some(label)) = (parts.next(), parts.next()) else {
            return Err(syn::Error::new_spanned(
                field,
                format!("option `{entry}` must be `value:Label` or `value:Label:Description`"),
            ));
        };
        out.push(match parts.next() {
            Some("") => {
                return Err(syn::Error::new_spanned(
                    field,
                    format!("option `{entry}` has an empty description; drop the trailing `:`"),
                ))
            }
            Some(description) => quote!(SelectOption::described(#value, #label, #description)),
            None => quote!(SelectOption::new(#value, #label)),
        });
    }
    Ok(out)
}

fn build_web(field: &syn::Field, attrs: &FieldAttrs) -> syn::Result<proc_macro2::TokenStream> {
    let spec = attrs.web.as_deref().unwrap_or("allow");
    let ts = if spec == "allow" {
        quote!(WebWritePolicy::Allow)
    } else if let Some(reason) = spec.strip_prefix("elevation:") {
        quote!(WebWritePolicy::RequiresElevation { reason: #reason.to_string() })
    } else if let Some(reason) = spec.strip_prefix("local_only:") {
        quote!(WebWritePolicy::LocalOnly { reason: #reason.to_string() })
    } else {
        return Err(syn::Error::new_spanned(
            field,
            format!("unknown web policy `{spec}`"),
        ));
    };
    Ok(ts)
}

fn build_repo_policy(
    field: &syn::Field,
    attrs: &FieldAttrs,
    section_default: &proc_macro2::TokenStream,
) -> syn::Result<proc_macro2::TokenStream> {
    let Some(spec) = attrs.repo.as_deref() else {
        return Ok(section_default.clone());
    };
    let ts = match spec {
        "allow" => quote!(RepoPolicy::Allow),
        "deny" => quote!(RepoPolicy::Deny),
        other => {
            return Err(syn::Error::new_spanned(
                field,
                format!("unknown repo policy `{other}` (expected \"allow\" or \"deny\")"),
            ))
        }
    };
    Ok(ts)
}

fn build_validation(
    field: &syn::Field,
    attrs: &FieldAttrs,
) -> syn::Result<proc_macro2::TokenStream> {
    let spec = attrs.validate.as_deref().unwrap_or("none");
    let ts = match spec {
        "none" => quote!(ValidationKind::None),
        "nonempty" => quote!(ValidationKind::NonEmptyString),
        "memory_limit" => quote!(ValidationKind::MemoryLimit),
        "volume_list" => quote!(ValidationKind::VolumeList),
        "env_list" => quote!(ValidationKind::EnvList),
        "port_mapping_list" => quote!(ValidationKind::PortMappingList),
        "server_list" => quote!(ValidationKind::ServerList),
        "volume_ignore_list" => quote!(ValidationKind::VolumeIgnoreList),
        "capability_list" => quote!(ValidationKind::CapabilityList),
        "security_opt_list" => quote!(ValidationKind::SecurityOptList),
        "network" => quote!(ValidationKind::Network),
        "systemd_slice" => quote!(ValidationKind::SystemdSlice),
        "string_set" => quote!(ValidationKind::StringSet),
        range if range.starts_with("range:") => {
            let parts: Vec<&str> = range.trim_start_matches("range:").split(':').collect();
            if parts.is_empty() || parts.len() > 2 {
                return Err(syn::Error::new_spanned(
                    field,
                    "range must be `range:min` or `range:min:max`",
                ));
            }
            let min: u64 = parts
                .first()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| syn::Error::new_spanned(field, "range needs min"))?;
            let max = match parts.get(1) {
                Some(s) => {
                    let m: u64 = s
                        .parse()
                        .map_err(|_| syn::Error::new_spanned(field, "range max not a u64"))?;
                    quote!(::std::option::Option::Some(#m))
                }
                None => quote!(::std::option::Option::None),
            };
            quote!(ValidationKind::RangeU64 { min: #min, max: #max })
        }
        other => {
            return Err(syn::Error::new_spanned(
                field,
                format!("unknown validate rule `{other}`"),
            ))
        }
    };
    Ok(ts)
}

fn opt_i64(v: Option<i64>) -> proc_macro2::TokenStream {
    match v {
        Some(n) => quote!(::std::option::Option::Some(#n)),
        None => quote!(::std::option::Option::None),
    }
}

fn doc_comment(field: &syn::Field) -> Option<String> {
    let mut lines = Vec::new();
    for attr in &field.attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let syn::Meta::NameValue(nv) = &attr.meta {
            if let syn::Expr::Lit(expr) = &nv.value {
                if let syn::Lit::Str(s) = &expr.lit {
                    lines.push(s.value().trim().to_string());
                }
            }
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join(" ").trim().to_string())
    }
}

fn humanize(field_name: &str) -> String {
    let spaced = field_name.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::expand;

    fn assert_expand_error(source: &str, expected: &str) {
        let input = syn::parse_str::<syn::DeriveInput>(source).expect("valid Rust input");
        let error = expand(input).expect_err(source).to_string();
        assert!(error.contains(expected), "{source}: {error}");
    }

    #[test]
    fn rejects_invalid_section_shapes_and_unannotated_fields() {
        for (item, expected) in [
            ("enum Section { Value }", "can only derive on structs"),
            ("union Section { value: u64 }", "can only derive on structs"),
            ("struct Section(u64);", "requires named fields"),
            ("struct Section;", "requires named fields"),
            ("struct Section { value: u64 }", "needs #[setting(...)]"),
        ] {
            assert_expand_error(
                &format!("#[setting_section(name = \"test\", category = \"Test\")] {item}"),
                expected,
            );
        }
    }

    #[test]
    fn rejects_invalid_section_attributes() {
        for (attributes, expected) in [
            ("", "missing #[setting_section(name"),
            ("category = \"Test\"", "missing #[setting_section(name"),
            ("name = \"test\"", "missing #[setting_section(category"),
            (
                "name = \"test\", category = \"Test\", unknown = \"value\"",
                "unknown setting_section key",
            ),
            (
                "name = \"test\", category = \"Test\", repo_default = \"ask\"",
                "unknown repo_default `ask`",
            ),
        ] {
            assert_expand_error(
                &format!("#[setting_section({attributes})] struct Section {{}}"),
                expected,
            );
        }
        assert_expand_error("struct Section {}", "missing #[setting_section(name");
    }

    #[test]
    fn rejects_invalid_setting_attributes() {
        for (attributes, expected) in [
            ("", "#[setting(widget = \"...\")] is required"),
            ("unknown = \"value\"", "unknown setting key `unknown`"),
            ("widget = \"unknown\"", "unknown widget `unknown`"),
            (
                "widget = \"text\", unit = \"seconds\"",
                "need `widget = \"number\"`",
            ),
            (
                "widget = \"text\", zero = \"off\"",
                "need `widget = \"number\"`",
            ),
            (
                "widget = \"text\", on_default = 1",
                "need `widget = \"number\"`",
            ),
            (
                "widget = \"number\", unit = \"bytes\"",
                "unknown unit `bytes`",
            ),
            (
                "widget = \"number\", zero = \"none\"",
                "unknown zero meaning `none`",
            ),
            (
                "widget = \"number\", on_default = 1",
                "`on_default` needs `zero`",
            ),
            ("widget = \"slider\", max = 10", "slider needs min"),
            ("widget = \"slider\", min = 0", "slider needs max"),
            (
                "widget = \"slider\", min = 0, max = 10, step = 0",
                "slider step must be > 0",
            ),
            (
                "widget = \"slider\", min = 10, max = 0",
                "slider min must be <= max",
            ),
            ("widget = \"select\"", "select needs options"),
            (
                "widget = \"select\", options = \"\"",
                "must be `value:Label`",
            ),
            (
                "widget = \"select\", options = \"value\"",
                "must be `value:Label`",
            ),
            (
                "widget = \"select\", options = \"a:A,b\"",
                "option `b` must be",
            ),
            (
                "widget = \"select\", options = \"a:A:\"",
                "has an empty description",
            ),
            (
                "widget = \"text\", web = \"deny\"",
                "unknown web policy `deny`",
            ),
            (
                "widget = \"text\", repo = \"ask\"",
                "unknown repo policy `ask`",
            ),
            (
                "widget = \"text\", validate = \"unknown\"",
                "unknown validate rule `unknown`",
            ),
            (
                "widget = \"number\", validate = \"range:\"",
                "range needs min",
            ),
            (
                "widget = \"number\", validate = \"range:x\"",
                "range needs min",
            ),
            (
                "widget = \"number\", validate = \"range:-1\"",
                "range needs min",
            ),
            (
                "widget = \"number\", validate = \"range:0:\"",
                "range max not a u64",
            ),
            (
                "widget = \"number\", validate = \"range:0:x\"",
                "range max not a u64",
            ),
            (
                "widget = \"number\", validate = \"range:0:-1\"",
                "range max not a u64",
            ),
            (
                "widget = \"number\", validate = \"range:0:1:2\"",
                "range must be",
            ),
            (
                "widget = \"text\", tui_only, web_only",
                "cannot be both `tui_only` and `web_only`",
            ),
            (
                "widget = \"list\", validate = \"string_set\"",
                "`string_set` needs `global_only`",
            ),
            (
                "widget = \"text\", platforms = \"macos,windows\"",
                "unknown platform `windows`",
            ),
        ] {
            assert_expand_error(
                &format!(
                    "#[setting_section(name = \"test\", category = \"Test\")] \
                     struct Section {{ #[setting({attributes})] value: u64 }}"
                ),
                expected,
            );
        }
    }

    #[test]
    fn accepts_setting_constraint_boundaries() {
        for attributes in [
            "skip",
            "widget = \"number\", unit = \"seconds\", zero = \"off\", on_default = 1",
            "widget = \"slider\", min = 0, max = 0",
            "widget = \"slider\", min = 0, max = 10, step = 1",
            "widget = \"select\", options = \"a:A,b:B:Description\"",
            "widget = \"number\", validate = \"range:0\"",
            "widget = \"number\", validate = \"range:0:0\"",
            "widget = \"list\", validate = \"string_set\", global_only",
            "widget = \"text\", platforms = \"macos, linux\", tui_only",
            "widget = \"text\", platforms = \"linux\", web_only",
        ] {
            let source = format!(
                "#[setting_section(name = \"test\", category = \"Test\")] \
                 struct Section {{ #[setting({attributes})] value: u64 }}"
            );
            let input = syn::parse_str::<syn::DeriveInput>(&source).expect("valid Rust input");
            expand(input).unwrap_or_else(|error| panic!("{source}: {error}"));
        }
    }
}
