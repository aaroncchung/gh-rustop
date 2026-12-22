use gh_rustop_state::store::settings::{
    SummaryProvider::{self, *},
    SummarySettings,
};
use gh_rustop_state::summary::{ADD_KEY_FOR_MODELS, ClaudeAuth, SummaryModel, available, claude_auth, key_env, still_current, valid_model};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputState};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::{Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::dialogs::{Modal, SUMMARY_SECTION};
use crate::kit::{Ico, icon};

#[derive(Debug, Default)]
pub(crate) struct ModelCatalog {
    pub(crate) key: Option<(SummaryProvider, bool)>,
    pub(crate) loading: bool,
    pub(crate) models: Vec<SummaryModel>,
    pub(crate) error: Option<&'static str>,
    pub(crate) generation: u64,
}

impl ModelCatalog {
    pub(crate) fn reset(&mut self) {
        self.key = None;
        self.loading = false;
        self.models.clear();
        self.error = None;
        self.generation = self.generation.wrapping_add(1);
    }
}

fn auth_label(auth: ClaudeAuth) -> &'static str {
    match auth {
        ClaudeAuth::Account => "Claude account",
        ClaudeAuth::ApiKey => "API key",
        ClaudeAuth::Cloud => "Cloud provider",
        ClaudeAuth::OAuthToken => "OAuth token",
        ClaudeAuth::Other => "Unknown billing",
    }
}

fn needs_confirmation(previous: Option<ClaudeAuth>, current: ClaudeAuth) -> bool {
    previous.unwrap_or(ClaudeAuth::Account) != current
}

fn reset_model(settings: &mut SummarySettings) {
    settings.model.clear();
}

fn active_provider(settings: &SummarySettings) -> Option<SummaryProvider> {
    settings.provider.filter(|&p| available(p, settings.use_api_key))
}

fn choose_provider(settings: &mut SummarySettings, provider: Option<SummaryProvider>) {
    if settings.provider == provider && active_provider(settings) == provider {
        return;
    }
    settings.provider = provider;
    if provider.is_some_and(|p| !available(p, settings.use_api_key)) {
        settings.use_api_key = !settings.use_api_key;
    }
    reset_model(settings);
}

fn picker_options(catalog: &ModelCatalog, use_api_key: bool) -> Vec<SummaryModel> {
    if !catalog.models.is_empty() {
        catalog.models.clone()
    } else if !use_api_key {
        vec![SummaryModel { id: String::new(), label: "CLI default".into() }]
    } else {
        Vec::new()
    }
}

fn needs_manual_model_input(loading: bool, load_error: Option<&'static str>) -> bool {
    !loading && load_error.is_some_and(|err| err != ADD_KEY_FOR_MODELS)
}

fn selected_label(options: &[SummaryModel], current: &str, use_api_key: bool, loading: bool) -> String {
    if let Some(found) = options.iter().find(|m| m.id == current) {
        return found.label.clone();
    }
    if !current.is_empty() {
        return current.to_owned();
    }
    if !use_api_key {
        "CLI default".into()
    } else if loading {
        "Loading models…".into()
    } else {
        "Choose a model".into()
    }
}

impl AppView {
    pub(crate) fn refresh_summary_models(&mut self, provider: SummaryProvider, use_api_key: bool, cx: &mut Context<Self>) {
        self.summary_model_input = None;
        self.summary_models.key = Some((provider, use_api_key));
        self.summary_models.loading = true;
        self.summary_models.models.clear();
        self.summary_models.error = None;
        self.summary_models.generation = self.summary_models.generation.wrapping_add(1);
        let generation = self.summary_models.generation;
        let ctrl = self.ctrl.clone();
        cx.spawn(async move |this, cx| {
            let result = ctrl.list_summary_models(provider, use_api_key).await;
            let _ = this.update(cx, |v, cx| {
                if v.summary_models.generation != generation || v.summary_models.key != Some((provider, use_api_key)) {
                    return;
                }
                v.summary_models.loading = false;
                match result {
                    Ok(models) => {
                        v.summary_models.models = models;
                        v.summary_models.error = None;
                    }
                    Err(err) => {
                        v.summary_models.models.clear();
                        v.summary_models.error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn settings_summaries(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.settings.summaries.clone();
        let p = self.palette(cx);
        let active = active_provider(&s);
        let intro = "Generate message sends checked filenames and changes, nearby unchanged lines and recent commit titles to the provider. Exclude secrets, personal data and confidential code.";
        let privacy = v_flex().w_full().pt_2().gap_1().text_sm().child(div().font_weight(FontWeight::SEMIBOLD).child("AI summary privacy policy")).children(
            include_str!("../../../docs/ai-summary-privacy.txt").lines().filter(|line| !line.is_empty()).map(|line| div().text_color(p.muted).child(line)),
        );
        let panel = v_flex()
            .w_full()
            .gap_1()
            .child(div().text_sm().text_color(p.muted).child(intro))
            .when(active != s.provider, |el| {
                el.child(div().text_sm().text_color(p.warn).child("Your saved access method is unavailable. Summaries are off until you choose a provider."))
            })
            .child(self.choice(
                "summary-provider",
                "Provider",
                &[("Off", None), ("OpenAI", Some(OpenAi)), ("Anthropic", Some(Anthropic)), ("Google", Some(Google))],
                active,
                |s, provider| choose_provider(&mut s.summaries, provider),
                cx,
            ));
        let Some(provider) = active else { return panel.child(privacy).into_any_element() };
        if self.summary_models.key != Some((provider, s.use_api_key)) {
            self.refresh_summary_models(provider, s.use_api_key, cx);
        }
        let loading = self.summary_models.loading;
        let load_error = self.summary_models.error;
        let options = picker_options(&self.summary_models, s.use_api_key);
        let selected = selected_label(&options, &s.model, s.use_api_key, loading);
        let current_model = s.model.clone();
        let view = cx.entity().downgrade();
        let picker = Button::new("summary-model").small().label(selected).child(icon(Ico::ChevronDown).size(px(12.))).dropdown_menu_with_anchor(
            Corner::TopRight,
            move |mut menu, _, _| {
                menu = menu.scrollable(true).max_h(px(320.));
                for m in &options {
                    let id = m.id.clone();
                    menu = menu.item(PopupMenuItem::new(m.label.clone()).checked(m.id == current_model).on_click(on_menu(&view, move |v, _, _| {
                        v.update(|s| s.summaries.model = id.clone());
                    })));
                }
                if loading {
                    menu = menu.item(PopupMenuItem::new("Loading models…").disabled(true));
                } else if options.is_empty()
                    && let Some(err) = load_error
                {
                    menu = menu.item(PopupMenuItem::new(err).disabled(true));
                }
                menu
            },
        );
        let refresh =
            Button::new("refresh-summary-models").ghost().small().icon(icon(Ico::RefreshCw)).disabled(loading).on_click(cx.listener(move |v, _, _, cx| {
                v.refresh_summary_models(provider, s.use_api_key, cx);
                cx.notify();
            }));
        let model_control = h_flex().gap_1().items_center().child(picker).child(refresh);
        let access = if available(provider, !s.use_api_key) {
            self.choice(
                "summary-access",
                "Access",
                &[(if provider == Anthropic { "Claude Code CLI" } else { "Subscription" }, false), ("API key", true)],
                s.use_api_key,
                |s, api| {
                    if s.summaries.use_api_key != api {
                        s.summaries.use_api_key = api;
                        reset_model(&mut s.summaries);
                    }
                },
                cx,
            )
        } else {
            self.setting_row("Access", None, div().text_sm().child("Antigravity CLI only"), false, cx)
        };
        let manual_input = needs_manual_model_input(loading, load_error).then(|| {
            let field = self.summary_model_input.get_or_insert_with(|| {
                let placeholder = match (provider, s.use_api_key) {
                    (OpenAi, _) => "Model ID (e.g. gpt-5.4-mini)",
                    (Anthropic, true) => "Model ID (e.g. claude-haiku-4-5)",
                    (Anthropic, false) => "Model ID or alias (e.g. haiku)",
                    (Google, true) => "Model ID (e.g. gemini-3.8-flash)",
                    (Google, false) => "Model ID (e.g. gemini-4-hydrogen)",
                };
                cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
            });
            h_flex().w_full().gap_2().child(Input::new(field).small().flex_1().min_w_0()).child(
                Button::new("set-summary-model")
                    .small()
                    .label("Use model")
                    .on_click(cx.listener(move |v, _, _, cx| v.apply_custom_model(provider, s.use_api_key, cx))),
            )
        });
        let panel = panel
            .child(access)
            .child(self.setting_row("Model", None, model_control, false, cx))
            .when(loading, |el| el.child(div().text_sm().text_color(p.muted).child("Loading available models…")))
            .when(!loading, |el| el.when_some(load_error, |el, err| el.child(div().text_sm().text_color(p.warn).child(err))))
            .when_some(manual_input, |el, row| el.child(row));
        if !s.use_api_key {
            let help = match provider {
                OpenAi => "Sign in to Codex CLI with ChatGPT using codex login.",
                Anthropic => {
                    "Use claude auth login for your Claude account. CLI credentials, including API keys and cloud providers, can take priority and incur charges."
                }
                Google => "Sign in to Antigravity CLI using agy login.",
            };
            return panel
                .when_some(self.local_toast.clone(), |el, text| el.child(div().text_sm().child(text)))
                .child(div().text_sm().text_color(p.muted).child(format!("{help} The CLI must be on PATH.")))
                .when(provider == Anthropic, |el| {
                    let status = self.claude_auth.map_or_else(
                        || "Credentials checked when you click Generate message.".to_string(),
                        |auth| format!("Last sign-in check · {}", auth_label(auth)),
                    );
                    el.child(div().text_sm().child(status))
                })
                .child(privacy)
                .into_any_element();
        }
        let key = self.summary_key.get_or_insert_with(|| cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("New API key")));
        let name = if provider == Google { "Gemini API key" } else { "API key" };
        panel
            .child(
                div()
                    .text_sm()
                    .text_color(p.muted)
                    .child(format!("{name} · Save to the system keychain or set {}. API usage is billed separately.", key_env(provider))),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(Input::new(key).small().flex_1().min_w_0())
                    .child(
                        Button::new("save-summary-key")
                            .small()
                            .label("Save key")
                            .disabled(self.saving_key)
                            .on_click(cx.listener(move |v, _, _, cx| v.change_key(provider, true, cx))),
                    )
                    .child(
                        Button::new("remove-summary-key")
                            .small()
                            .label("Remove")
                            .disabled(self.saving_key)
                            .on_click(cx.listener(move |v, _, _, cx| v.change_key(provider, false, cx))),
                    ),
            )
            .when_some(self.local_toast.clone(), |el, text| el.child(div().text_sm().child(text)))
            .child(privacy)
            .into_any_element()
    }

    fn apply_custom_model(&mut self, provider: SummaryProvider, use_api_key: bool, cx: &mut Context<Self>) {
        let Some(field) = self.summary_model_input.as_ref() else { return };
        let id = field.read(cx).value().trim().to_owned();
        if id.is_empty() || !valid_model(provider, use_api_key, &id) {
            self.local_toast = Some("Enter a valid model ID.".into());
            cx.notify();
            return;
        }
        self.summary_model_input = None;
        self.local_toast = None;
        self.update(|s| s.summaries.model = id);
        cx.notify();
    }

    fn change_key(&mut self, provider: SummaryProvider, save: bool, cx: &mut Context<Self>) {
        let key = if save {
            let Some(field) = self.summary_key.as_ref() else { return };
            let key = field.read(cx).value().trim().to_owned();
            if key.is_empty() {
                self.local_toast = Some("Enter a key first.".into());
                cx.notify();
                return;
            }
            Some(key)
        } else {
            None
        };
        self.summary_key = None;
        self.saving_key = true;
        self.local_toast = None;
        cx.notify();
        let ctrl = self.ctrl.clone();
        cx.spawn(async move |this, cx| {
            let result = ctrl.set_summary_key(provider, key).await;
            let _ = this.update(cx, |v, cx| {
                v.saving_key = false;
                let ok = result.is_ok();
                let viewing = v.modal == Modal::Settings && v.settings_section == SUMMARY_SECTION && v.state.settings.summaries.provider == Some(provider);
                if viewing {
                    v.local_toast = Some(result.unwrap_or_else(str::to_owned));
                    if ok && v.state.settings.summaries.use_api_key {
                        v.refresh_summary_models(provider, true, cx);
                    }
                } else if ok {
                    v.summary_models.reset();
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn generate_button(&self, enabled: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.state.settings.summaries;
        let active = active_provider(s);
        let provider = match (active, s.use_api_key) {
            (None, _) => "Set up AI",
            (Some(OpenAi), false) => "ChatGPT",
            (Some(Anthropic), false) => "Claude CLI",
            (Some(Google), false) => "Antigravity",
            (Some(OpenAi), true) => "OpenAI API",
            (Some(Anthropic), true) => "Anthropic API",
            (Some(Google), true) => "Gemini API",
        };
        let open = |v: &mut AppView, _: &ClickEvent, w: &mut Window, cx: &mut Context<AppView>| {
            v.settings_section = SUMMARY_SECTION;
            v.open_modal(Modal::Settings, w, cx);
        };
        let controls =
            h_flex().w_full().justify_between().child(Button::new("summary-settings").ghost().xsmall().label(provider).on_click(cx.listener(open))).child(
                Button::new("generate-summary")
                    .xsmall()
                    .label(if self.generating { "Generating…" } else { "Generate message" })
                    .disabled(!enabled || self.generating)
                    .on_click(cx.listener(move |v, event, w, cx| {
                        if active_provider(&v.state.settings.summaries).is_none() {
                            open(v, event, w, cx);
                        } else if !v.generating {
                            v.generate_summary(w, cx);
                        }
                    })),
            );
        v_flex()
            .w_full()
            .gap_1()
            .child(controls)
            .when_some(self.claude_auth, |el, auth| {
                el.child(div().text_size(self.metrics().caption).child(format!("Last sign-in check · {}", auth_label(auth))))
            })
            .when(active.is_some(), |el| {
                el.child(
                    div()
                        .text_size(self.metrics().caption)
                        .text_color(self.palette(cx).muted)
                        .child("AI can be wrong. Check the summary and description against the diff before committing."),
                )
            })
    }

    fn generate_summary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let start = self.state.clone();
        let before = self.summary.read(cx).value();
        let before_desc = self.description.read(cx).value();
        let amend = self.amend;
        let ctrl = self.ctrl.clone();
        self.generating = true;
        self.summary_error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let settings = &start.settings.summaries;
            if settings.provider == Some(Anthropic) && !settings.use_api_key {
                let status = ctrl.runtime().spawn(claude_auth()).await.unwrap_or(Err("Claude Code sign-in check interrupted."));
                let proceed = this.update_in(cx, |v, _, cx| {
                    let current = v.summary.read(cx).value() == before
                        && v.description.read(cx).value() == before_desc
                        && v.amend == amend
                        && still_current(&start, &v.state);
                    if current {
                        let previous = v.claude_auth;
                        v.claude_auth = status.ok();
                        match status {
                            Ok(auth) if !needs_confirmation(previous, auth) => {
                                cx.notify();
                                return true;
                            }
                            Ok(_) => v.summary_error = Some("Claude Code may incur charges. Click Generate message again to use the method shown."),
                            Err(msg) => v.summary_error = Some(msg),
                        }
                    }
                    v.generating = false;
                    cx.notify();
                    false
                });
                if !matches!(proceed, Ok(true)) {
                    return;
                }
            }
            let result = ctrl.generate_summary(start.clone()).await;
            let _ = this.update_in(cx, |v, window, cx| {
                v.generating = false;
                if v.summary.read(cx).value() == before
                    && v.description.read(cx).value() == before_desc
                    && v.amend == amend
                    && still_current(&start, &v.state)
                    && still_current(&start, &ctrl.snapshot())
                {
                    match result {
                        Ok((subject, body)) => {
                            // Use normal edits so Undo restores the previous draft.
                            v.summary.update(cx, |input, cx| input.replace_text_in_range(Some(0..before.encode_utf16().count()), &subject, window, cx));
                            v.description.update(cx, |input, cx| input.replace_text_in_range(Some(0..before_desc.encode_utf16().count()), &body, window, cx));
                        }
                        Err(msg) => v.summary_error = Some(msg),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ADD_KEY_FOR_MODELS, Anthropic, Google, ModelCatalog, OpenAi, SummaryModel, SummarySettings, active_provider, available, choose_provider,
        needs_manual_model_input, picker_options, selected_label,
    };

    #[test]
    fn provider_changes_select_a_supported_access_method_and_clear_stale_model() {
        let mut s = SummarySettings { provider: Some(OpenAi), use_api_key: false, model: "old-model".into() };
        for provider in [Anthropic, Google, OpenAi] {
            choose_provider(&mut s, Some(provider));
            assert_eq!(active_provider(&s), Some(provider));
            assert!(s.model.is_empty());
        }
    }

    #[test]
    fn picker_options_and_labels_reflect_catalog_state() {
        let mut catalog = ModelCatalog::default();
        assert_eq!(picker_options(&catalog, false), vec![SummaryModel { id: String::new(), label: "CLI default".into() }]);
        assert!(picker_options(&catalog, true).is_empty());
        assert_eq!(selected_label(&[], "", true, true), "Loading models…");
        assert_eq!(selected_label(&[], "", true, false), "Choose a model");
        assert_eq!(selected_label(&[], "saved-id", true, true), "saved-id");
        assert!(!needs_manual_model_input(true, Some("failed")));
        assert!(!needs_manual_model_input(false, None));
        assert!(!needs_manual_model_input(false, Some(ADD_KEY_FOR_MODELS)));
        assert!(needs_manual_model_input(false, Some("API key lacks permission to list models.")));

        catalog.models =
            vec![SummaryModel { id: String::new(), label: "CLI default (Opus 5.5)".into() }, SummaryModel { id: "haiku".into(), label: "Haiku 5.5".into() }];
        let opts = picker_options(&catalog, false);
        assert_eq!(selected_label(&opts, "", false, false), "CLI default (Opus 5.5)");
        assert_eq!(selected_label(&opts, "haiku", false, false), "Haiku 5.5");
        assert_eq!(selected_label(&opts, "custom", false, false), "custom");
    }

    #[test]
    fn claude_confirms_separate_billing_and_method_changes() {
        use super::ClaudeAuth::*;
        use super::needs_confirmation;
        assert!(!needs_confirmation(None, Account));
        for auth in [ApiKey, Cloud, OAuthToken, Other] {
            assert!(needs_confirmation(None, auth));
            assert!(needs_confirmation(Some(Account), auth));
            assert!(!needs_confirmation(Some(auth), auth));
        }
        assert!(needs_confirmation(Some(ApiKey), Cloud));
    }

    #[test]
    fn an_unavailable_saved_mode_requires_an_explicit_choice() {
        let mut s = SummarySettings { provider: Some(Google), use_api_key: true, model: "saved".into() };
        if !available(Google, true) {
            assert_eq!(active_provider(&s), None);
            choose_provider(&mut s, Some(Google));
            assert!(!s.use_api_key);
            assert_eq!(active_provider(&s), Some(Google));
            assert_ne!(s.model, "saved");
        }
    }
}
