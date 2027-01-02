//! Setting up Slack one step at a time, in the order Slack's own pages go,
//! and changing it later. Nothing is saved before the last step.

use api::slack::{Check, Config, Person, Probe, Status, Tokens, Update};
use gpui_kit::assets::IconName as Extra;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use runner_core::model::level_name;
use runner_core::project::Listing;
use runner_core::{ByProvider, Provider};

use super::Integrations;
use super::choices::{Chooser, Kind, validate};
use crate::manage::effort_menu;
use crate::model_list::{ModelList, Offer};
use crate::runs::Place;
use crate::{settings, theme};

const MANIFEST: &str = include_str!("../../../../deploy/slack-manifest.yaml");
const APPS: &str = "https://api.slack.com/apps";
const CHANNELS: &str = "It always answers in your DMs. Before you add a channel, invite it there \
                        in Slack.";

type Field = Entity<InputState>;
type Cx<'a> = Context<'a, Integrations>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd)]
enum Step {
    Create,
    App,
    Bot,
    Owner,
    Work,
}

impl Step {
    const ALL: [Self; 5] = [Self::Create, Self::App, Self::Bot, Self::Owner, Self::Work];

    fn title(self) -> &'static str {
        match self {
            Self::Create => "Create a Slack app",
            Self::App => "Copy its app token",
            Self::Bot => "Install it and copy the bot token",
            Self::Owner => "Choose yourself",
            Self::Work => "Choose what it can work on",
        }
    }
}

/// What the button of the open step does.
enum Next {
    Show(Step),
    Check,
    Save(Box<Update>, String),
}

fn text(field: &Field, cx: &App) -> String {
    field.read(cx).value().trim().into()
}

/// One workspace can have an app for this Mac and one for the server. Only
/// their names tell them apart there.
fn manifest(name: &str, draft_runs: bool) -> String {
    let yaml = MANIFEST.replace("name: gratefulagents\n", &format!("name: {name}\n"));
    if draft_runs {
        // Only the two opt-in blocks have a # before their indentation.
        yaml.replace("\n#    ", "\n    ")
    } else {
        yaml
    }
}

/// What to call one more app, to tell it from the others in Slack. Names there
/// have at most 35 characters, and a bot's are plain letters without spaces.
fn app_name(project: Option<&str>, place: Place) -> String {
    let words = project.unwrap_or(match place {
        Place::Here => "mac",
        Place::Cloud => "cloud",
    });
    let words = words.to_lowercase();
    let words = words.split(|c: char| !c.is_alphanumeric());
    let mut name = "gratefulagents".to_owned();
    for word in words.filter(|word| !word.is_empty() && word.is_ascii()) {
        if name.len() + word.len() < 35 {
            name = format!("{name}-{word}");
        }
    }
    match name.contains('-') {
        true => name,
        false => name + "-project",
    }
}

/// Slack's page for a new app, filled in. Comments would only lengthen it.
fn create_link(manifest: &str) -> String {
    let mut link = format!("{APPS}?new_app=1&manifest_yaml=");
    for line in manifest.lines() {
        let line = line.split("  #").next().unwrap_or_default().trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        for byte in line.bytes().chain(*b"\n") {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                link.push(byte.into());
            } else {
                link.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    link
}

/// The page to install the app from. Its app token says which app it is.
fn install_link(token: &str) -> String {
    let plain = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit();
    match token.split('-').nth(2) {
        Some(id) if id.starts_with('A') && id.bytes().all(plain) => format!("{APPS}/{id}/oauth"),
        _ => APPS.into(),
    }
}

/// Slack's tokens say what they are, and the two are easy to mix up.
fn token(given: &str, prefix: &str) -> Result<(), String> {
    if given.starts_with(prefix) {
        return Ok(());
    }
    let other = [
        ("xapp-", "an app token"),
        ("xoxb-", "a bot token"),
        ("xoxp-", "a user token"),
    ]
    .into_iter()
    .find(|(other, _)| given.starts_with(other));
    Err(match other {
        _ if given.is_empty() => "Paste the token first.".into(),
        Some((_, what)) => format!("That is {what}. Paste the one that starts with {prefix}"),
        None => format!("This token has to start with {prefix}"),
    })
}

fn initial(status: &Status, place: Place) -> Config {
    let mut config = status.config.clone().unwrap_or_default();
    if place == Place::Here {
        if status.config.is_none() {
            config.branch = "HEAD".into();
        }
        config.commanders.clear();
    }
    config
}

pub(super) struct Editor {
    pub(super) place: Place,
    /// Whose Slack it is, if it isn't for all other runs.
    project: Option<Listing>,
    /// The open step. A saved connection has none, and shows all at once.
    step: Option<Step>,
    app: Field,
    bot: Field,
    user: Field,
    branch: Field,
    model: Field,
    models: Entity<ModelList>,
    effort: Field,
    idle: Field,
    owner: Entity<Chooser>,
    repos: Entity<Chooser>,
    channels: Entity<Chooser>,
    /// Cloud supports teammate requests only without a personal sign-in.
    teammates: Option<Entity<Chooser>>,
    remove_user: bool,
    direct: bool,
    draft_runs: bool,
    code: bool,
    conversation: bool,
    show_channels: bool,
    show_options: bool,
    show_tokens: bool,
    copied: bool,
    check: Option<Check>,
    /// Listing channels and people, while the form stays usable.
    pub(super) reading: Option<Task<()>>,
    /// Why they could not be listed.
    pub(super) unlisted: Option<SharedString>,
}

impl Editor {
    pub(super) fn new(
        status: &Status,
        page: &Integrations,
        window: &mut Window,
        cx: &mut Cx,
    ) -> Self {
        let place = page.place();
        let project = page.project(cx);
        let saved = status.config.is_some();
        let mut config = initial(status, place);
        if let (Place::Cloud, Some(project)) = (place, &project) {
            let own = api::slack::repositories(&project.workspaces).into_iter();
            config.repos = own.map(|(repo, _)| repo).collect();
        }
        if config.model.is_empty() {
            let defaults = page.service.defaults().unwrap_or_default();
            config.model = match place {
                Place::Here => page.service.available_model(defaults.model()),
                Place::Cloud => page
                    .state
                    .model_for_cloud(defaults.model())
                    .unwrap_or(defaults.model()),
            }
            .to_owned();
        }
        let mut field = |value: String, tip: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value)
                    .placeholder(tip)
            })
        };
        let head = match place {
            Place::Here => "HEAD",
            Place::Cloud => "main",
        };
        let branch = field(config.branch.clone(), head);
        let model = field(config.model.clone(), "Model ID");
        let effort = field(config.effort.clone().unwrap_or_default(), "Model default");
        let idle = field(config.idle_minutes.to_string(), "720");
        let mut secret = |kept: bool, tip: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(if kept { "Saved" } else { tip })
            })
        };
        let app = secret(saved, "xapp-…");
        let bot = secret(saved, "xoxb-…");
        let user = secret(status.has_user_token, "xoxp-…");
        for input in [&app, &bot] {
            cx.subscribe_in(input, window, |this, _, event, window, cx| match event {
                InputEvent::Change => this.retyped(cx),
                InputEvent::PressEnter { .. } => this.next(window, cx),
                _ => {}
            })
            .detach();
        }
        cx.subscribe_in(&model, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::Change) {
                this.model_changed(window, cx);
            }
        })
        .detach();
        let models = cx.new(|cx| ModelList::new(window, cx));
        cx.observe(&models, |_, _, cx| cx.notify()).detach();
        for input in [&user, &branch, &effort, &idle] {
            cx.subscribe(input, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.change(cx, |_| {});
                }
            })
            .detach();
        }
        let mut chooser = |kind, ids: &[String]| {
            let chooser = cx.new(|cx| {
                let chooser = Chooser::new(kind, ids, window, cx);
                match (kind, &project) {
                    (Kind::Repo, None) => chooser.github(page.repos.clone(), cx),
                    (Kind::Folder, None) => chooser.recent(page.service.clone(), cx),
                    (Kind::Folder, Some(project)) => {
                        chooser.of_project(page.service.clone(), project.id.clone(), cx)
                    }
                    _ => chooser,
                }
            });
            cx.observe(&chooser, |this, _, cx| this.change(cx, |_| {}))
                .detach();
            chooser
        };
        let repos = match place {
            Place::Here => chooser(Kind::Folder, &config.repos),
            Place::Cloud => chooser(Kind::Repo, &config.repos),
        };
        let channels = chooser(Kind::Channel, &config.channels);
        let owner = chooser(Kind::Owner, &[]);
        let teammates = (place == Place::Cloud && status.personal != Some(true))
            .then(|| chooser(Kind::Teammate, &config.commanders));
        // An older server would forget them.
        if status.lists_people {
            channels.update(cx, |list, cx| {
                list.choose_repos(repos.clone(), config.channel_repos, cx)
            });
        }
        Self {
            place,
            project,
            step: (!saved).then_some(Step::Create),
            app,
            bot,
            user,
            branch,
            model,
            models,
            effort,
            idle,
            owner,
            repos,
            channels,
            teammates,
            remove_user: false,
            direct: config.direct,
            draft_runs: config.draft_runs,
            code: config.code,
            conversation: config.conversation,
            show_channels: false,
            show_options: false,
            show_tokens: false,
            copied: false,
            check: None,
            reading: None,
            unlisted: None,
        }
    }

    fn chosen_owner(&self, cx: &App) -> Option<String> {
        self.owner.read(cx).selected.first().cloned()
    }

    pub(super) fn probe(&self, status: &Status, cx: &App) -> Probe {
        let owner = match &status.config {
            Some(config) => config.owner.clone(),
            None => self.chosen_owner(cx).unwrap_or_default(),
        };
        Probe {
            version: status.version,
            owner,
            tokens: Tokens {
                app: text(&self.app, cx),
                bot: text(&self.bot, cx),
                user: if self.remove_user {
                    String::new()
                } else {
                    text(&self.user, cx)
                },
                remove_user: self.remove_user,
                personal: None,
            },
        }
    }

    /// The branch of each repository is chosen in the project.
    fn has_branch(&self, cx: &App) -> bool {
        let own = self.project.is_some() && self.place == Place::Cloud;
        !own && !self.repos.read(cx).selected.is_empty()
    }

    /// `used` are the apps that are set up for something else.
    fn next(&self, status: &Status, used: &[String], cx: &App) -> Result<Next, SharedString> {
        Ok(match self.step {
            Some(Step::Create) => Next::Show(Step::App),
            Some(Step::App) => {
                let given = text(&self.app, cx);
                token(&given, "xapp-")?;
                super::separate(used, "", &given).map_err(|error| error.message)?;
                Next::Show(Step::Bot)
            }
            Some(Step::Bot) => {
                token(&text(&self.bot, cx), "xoxb-")?;
                // An older server has to be told first who the owner is.
                if self.check.is_some() || !status.lists_people {
                    Next::Show(Step::Owner)
                } else {
                    Next::Check
                }
            }
            Some(Step::Owner) => {
                let id = self.chosen_owner(cx).ok_or("Choose yourself first.")?;
                let known = self
                    .check
                    .as_ref()
                    .is_some_and(|c| c.owner == id || c.people.iter().any(|p| p.id == id));
                if known {
                    Next::Show(Step::Work)
                } else {
                    Next::Check
                }
            }
            Some(Step::Work) | None => {
                let (update, app_id) = self.update(status, cx)?;
                Next::Save(Box::new(update), app_id)
            }
        })
    }

    fn update(&self, status: &Status, cx: &App) -> Result<(Update, String), SharedString> {
        let (team, owner, app_id) = match (&status.config, &self.check) {
            (Some(saved), _) => (
                saved.team.clone(),
                saved.owner.clone(),
                status.app_id.clone(),
            ),
            (None, Some(check)) => (
                check.team.clone(),
                self.chosen_owner(cx).ok_or("Choose yourself first.")?,
                check.app_id.clone(),
            ),
            (None, None) => return Err("Check the tokens first.".into()),
        };
        let mut config = Config {
            team,
            owner,
            repos: self.repos.read(cx).selected.clone(),
            branch: text(&self.branch, cx),
            channels: self.channels.read(cx).selected.clone(),
            model: text(&self.model, cx),
            effort: Some(text(&self.effort, cx)).filter(|s| !s.is_empty()),
            idle_minutes: text(&self.idle, cx)
                .parse::<i64>()
                .ok()
                .filter(|n| (1..=525600).contains(n))
                .ok_or("Enter a thread timeout between 1 and 525600 minutes.")?,
            draft_runs: self.draft_runs,
            code: self.code,
            conversation: self.conversation && self.project.is_some(),
            ..Config::default()
        };
        validate(self.place, &config.repos)?;
        if !self.has_branch(cx) {
            // Discard any unfinished branch edit when the last repo is removed.
            config.branch = initial(status, self.place).branch;
        } else if config.branch.is_empty() {
            return Err("Enter the branch that runs start from.".into());
        }
        if !config.channels.is_empty() {
            config.direct = self.direct;
            if let Some(teammates) = &self.teammates {
                config.commanders = teammates.read(cx).selected.clone();
            }
            // What was chosen for one that has since been removed is dropped.
            config.channel_repos = self.channels.read(cx).channel_repos.clone();
            config.channel_repos.retain(|channel, repo| {
                config.channels.contains(channel) && config.repos.contains(repo)
            });
        }
        let tokens = self.probe(status, cx).tokens;
        for (given, prefix) in [
            (&tokens.app, "xapp-"),
            (&tokens.bot, "xoxb-"),
            (&tokens.user, "xoxp-"),
        ] {
            if !given.is_empty() {
                token(given, prefix)?;
            }
        }
        let update = Update {
            version: status.version,
            config,
            tokens,
        };
        Ok((update, app_id))
    }

    fn show(&mut self, step: Step, window: &mut Window, cx: &mut Cx) {
        self.step = Some(step);
        self.reading = None;
        let field = match step {
            Step::App => &self.app,
            Step::Bot => &self.bot,
            Step::Owner => {
                self.owner.update(cx, |owner, cx| owner.focus(window, cx));
                return;
            }
            Step::Create => return,
            Step::Work => {
                self.offer_teammates(cx);
                return;
            }
        };
        field.update(cx, |field, cx| field.focus(window, cx));
    }

    /// The owner needs nobody's approval, and so is not one of them.
    fn offer_teammates(&self, cx: &mut Cx) {
        let (Some(teammates), Some(check)) = (&self.teammates, &self.check) else {
            return;
        };
        let owner = self.chosen_owner(cx).unwrap_or_else(|| check.owner.clone());
        let others = check.people.iter().filter(|person| person.id != owner);
        let others: Vec<Person> = others.cloned().collect();
        teammates.update(cx, |list, cx| list.offer_people(&others, cx));
    }

    /// List who and what there is, and go on if a step waited for that.
    pub(super) fn checked(&mut self, check: Check, window: &mut Window, cx: &mut Cx) {
        self.owner.update(cx, |owner, cx| {
            owner.offer_people(&check.people, cx);
            if let ([only], true) = (&check.people[..], owner.selected.is_empty()) {
                owner.select(&only.id, cx);
            }
        });
        self.channels
            .update(cx, |list, cx| list.offer_channels(&check.channels, cx));
        self.check = Some(check);
        self.unlisted = None;
        match self.step {
            Some(Step::Bot) => self.show(Step::Owner, window, cx),
            Some(Step::Owner) => self.show(Step::Work, window, cx),
            _ => self.offer_teammates(cx),
        }
    }
}

impl Integrations {
    fn signed_in(&self, provider: Provider) -> bool {
        match self.place() {
            Place::Here => self.service.signed_in(provider),
            Place::Cloud => self.state.accounts[provider].on_server(),
        }
    }

    /// A model and how much it thinks, as the user knows both.
    pub(super) fn model_name(
        &self,
        place: Place,
        model: &str,
        effort: Option<&str>,
        cx: &App,
    ) -> String {
        let listed = self.models.read(cx).at(place).choice(model);
        let name = listed.map_or(model, |choice| choice.name.as_str());
        match effort {
            Some(effort) => format!("{name} ({})", level_name(effort)),
            None => name.to_owned(),
        }
    }

    /// A partial ID while typing tells us nothing about supported levels.
    fn model_changed(&mut self, window: &mut Window, cx: &mut Cx) {
        let Some(editor) = &self.editor else { return };
        let model = text(&editor.model, cx);
        let effort = text(&editor.effort, cx);
        if !effort.is_empty()
            && let Some(choice) = self.models.read(cx).at(editor.place).choice(&model)
            && !choice.has_effort(&effort)
        {
            editor
                .effort
                .update(cx, |field, cx| field.set_value("", window, cx));
        }
        self.change(cx, |_| {});
    }

    fn change(&mut self, cx: &mut Cx, change: impl FnOnce(&mut Editor)) {
        if let Some(editor) = &mut self.editor {
            change(editor);
            self.problem = None;
            cx.notify();
        }
    }

    /// Another token can belong to a workspace with other people and channels.
    /// A saved connection stays in its own.
    fn retyped(&mut self, cx: &mut Cx) {
        self.change(cx, |_| {});
        if let Some(editor) = &mut self.editor
            && editor.step.is_some()
            && editor.check.take().is_some()
        {
            let lists = [&editor.owner, &editor.channels];
            for list in lists.into_iter().chain(&editor.teammates) {
                list.update(cx, |list, cx| list.clear(cx));
            }
        }
    }

    fn show(&mut self, step: Step, window: &mut Window, cx: &mut Cx) {
        self.scroll.set_offset(Point::default());
        self.problem = None;
        if let Some(editor) = &mut self.editor {
            editor.show(step, window, cx);
        }
        cx.notify();
    }

    fn next(&mut self, window: &mut Window, cx: &mut Cx) {
        if self.busy || !self.available() {
            return;
        }
        let (Some(editor), Some(status)) = (&self.editor, &self.current().status) else {
            return;
        };
        let other = self.other();
        let used = [other.known, other.beside].concat();
        match editor.next(status, &used, cx) {
            Ok(Next::Show(step)) => self.show(step, window, cx),
            Ok(Next::Check) => self.test(window, cx),
            Ok(Next::Save(update, app_id)) => {
                let config = &update.config;
                if let Some(effort) = &config.effort
                    && let Some(choice) =
                        self.models.read(cx).at(editor.place).choice(&config.model)
                    && !choice.has_effort(effort)
                    && !status
                        .config
                        .as_ref()
                        .is_some_and(|old| old.model == config.model && old.effort == config.effort)
                {
                    self.problem = Some(format!("{} doesn’t support that reasoning effort. Choose a listed level or Model default.", choice.name).into());
                    cx.notify();
                    return;
                }
                self.save(*update, app_id, window, cx)
            }
            Err(why) => {
                self.problem = Some(why);
                cx.notify();
            }
        }
    }
}

impl Editor {
    /// The switch for draft runs, and under it what there is to know of them.
    fn drafts(&self, page: &Integrations, cx: &Cx) -> Vec<Div> {
        let switch = toggle(
            "slack-draft-runs",
            "Draft runs from my DMs and @mentions",
            "It sends you the message in a DM and asks what to do. Nothing runs until you reply \
             in that thread.",
            self.draft_runs,
            page.busy,
            |editor, on| {
                editor.draft_runs = on;
                editor.copied = false;
            },
            cx,
        );
        if !self.draft_runs {
            return vec![switch];
        }
        let more = v_flex()
            .w_full()
            .items_start()
            .gap(px(8.))
            .px(px(14.))
            .py(px(11.))
            .child(guide(
                "Slack will send this app messages you can see, including private conversations. Only DMs and messages that mention you become drafts.",
                cx,
            ));
        if self.step == Some(Step::Create) {
            return vec![switch, more];
        }
        let app = self.check.as_ref().map(|check| &check.app_id);
        let saved = page.current().status.as_ref().map(|status| &status.app_id);
        let url = app
            .or(saved)
            .map_or_else(|| APPS.to_owned(), |id| format!("{APPS}/{id}"));
        let more = more
            .child(guide(
                "If you didn’t choose this when creating the app, add *message.im*, *message.mpim*, *message.channels* and *message.groups* under *Event Subscriptions → Subscribe to events on behalf of users*. Reinstall the app as yourself.",
                cx,
            ))
            .child(
                open("slack-events", "Open Slack app settings")
                    .outline()
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            );
        vec![switch, more]
    }

    fn create(&self, page: &Integrations, cx: &Cx) -> Div {
        // Two apps in one workspace need two names.
        let other = page.other();
        let taken = !other.known.is_empty() || !other.beside.is_empty();
        let project = self.project.as_ref().map(Listing::title);
        let name = match taken {
            true => app_name(project.as_deref(), self.place),
            false => "gratefulagents".into(),
        };
        let manifest = manifest(&name, self.draft_runs);
        let link = create_link(&manifest);
        let create = open("create-slack-app", "Create app in Slack")
            .primary()
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.open_url(&link);
                this.show(Step::App, window, cx);
            }));
        let copy = Button::new("copy-slack-manifest")
            .small()
            .ghost()
            .label("Copy the manifest instead")
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(manifest.clone()));
                this.change(cx, |editor| editor.copied = true);
            }));
        let unique_notice = taken.then(|| {
            theme::notice(
                Icon::new(IconName::Info),
                cx.theme().muted_foreground,
                format!(
                    "Slack requires a separate app per connection, so this one is pre-named “{name}”."
                ),
                cx,
            )
        });
        v_flex()
            .gap(px(12.))
            .child(guide(
                "Slack opens with the name and permissions filled in. Pick your workspace, then choose *Next* and *Create*.",
                cx,
            ))
            .children(unique_notice)
            .child(settings::rows(self.drafts(page, cx), cx))
            .child(h_flex().flex_wrap().gap(px(8.)).child(create).child(copy))
            .children(self.copied.then(|| {
                guide(
                    "Copied. On Slack’s apps page choose *Create New App*, then *From a manifest*, and paste it.",
                    cx,
                )
            }))
    }

    fn app_token(&self, busy: bool, cx: &Cx) -> Div {
        let scope = |name: &'static str| {
            theme::mono(cx)
                .px(px(6.))
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .bg(theme::well(cx))
                .child(name)
        };
        v_flex()
            .gap(px(12.))
            .child(guide(
                "In the app’s settings, stay on *Basic Information* and scroll to *App-Level Tokens*. Choose *Generate Token and Scopes*, give it any name and add both of these:",
                cx,
            ))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(scope("connections:write"))
                    .child(scope("authorizations:read")),
            )
            .child(field("App token", &self.app, busy))
    }

    fn bot_token(&self, busy: bool, cx: &Cx) -> Div {
        let link = install_link(&text(&self.app, cx));
        let install = open("install-slack-app", "Open OAuth & Permissions")
            .outline()
            .on_click(move |_, _, cx| cx.open_url(&link));
        v_flex()
            .gap(px(12.))
            .child(guide(
                "On *OAuth & Permissions*, choose *Install to Workspace* and allow it. Then copy the *Bot User OAuth Token*.",
                cx,
            ))
            .child(h_flex().child(install))
            .child(field("Bot token", &self.bot, busy))
    }

    fn yourself(&self, cx: &Cx) -> Div {
        let why = match self.place {
            Place::Here => {
                "Only you can start runs on this Mac from Slack and answer its approval requests."
            }
            Place::Cloud => {
                "Only you can start runs. If you invite teammates to request work, you approve each request first."
            }
        };
        v_flex()
            .gap(px(12.))
            .child(guide(why, cx))
            .child(self.owner.clone())
    }

    fn channel_fields(&self, page: &Integrations, cx: &Cx) -> Div {
        let busy = page.busy;
        let reading = self.reading.is_some();
        let refresh = Button::new("refresh-slack-channels")
            .small()
            .ghost()
            // Its icon starts where the column does.
            .ml(px(-8.))
            .icon(theme::icon(Extra::RefreshCw, cx))
            .label(if reading {
                "Reading channels…"
            } else {
                "Refresh channels"
            })
            .disabled(busy || reading || !page.available())
            .on_click(cx.listener(|this, _, window, cx| this.list(window, cx)));
        let unlisted = self.unlisted.clone();
        let list = v_flex()
            .gap(px(8.))
            .child(self.channels.clone())
            .children(unlisted.map(|why| note(why, cx).text_color(cx.theme().danger)))
            .child(h_flex().child(refresh));
        if self.channels.read(cx).selected.is_empty() {
            return list;
        }
        let teammates = self.teammates.clone().map(|teammates| {
            settings::field("Teammates who can ask for work")
                .child(note(
                    "You approve each of their requests in your DMs before it starts.",
                    cx,
                ))
                .child(teammates)
        });
        let direct = toggle(
            "direct-slack",
            "Post answers directly in channels",
            match self.direct {
                true => "Everyone in those channels sees an answer before you have read it.",
                false => "You review each answer in your DMs before it is posted.",
            },
            self.direct,
            busy,
            |editor, on| editor.direct = on,
            cx,
        );
        v_flex()
            .gap(px(16.))
            .child(list)
            .children(teammates)
            .child(settings::rows([direct], cx))
    }

    fn model_field(&self, page: &Integrations, cx: &Cx) -> Div {
        let model = self.model.clone();
        let offer = Offer {
            button: arrow("slack-model", "Choose a default model", page.busy, cx),
            anchor: Anchor::TopRight,
            place: self.place,
            available: ByProvider::new(|plan| page.signed_in(plan)),
            now: text(&self.model, cx),
            only_listed: false,
            about: None,
            used: ByProvider::default(),
            sign_in: None,
        };
        let choose = move |id: String, window: &mut Window, cx: &mut App| {
            model.update(cx, |field, cx| field.replace_all(id, window, cx));
        };
        let list = ModelList::render(&self.models, offer, &page.models, choose, cx);
        let input = Input::new(&self.model).suffix(list).disabled(page.busy);
        labeled("Model", input)
    }

    fn effort_field(&self, page: &Integrations, cx: &Cx) -> Div {
        let models = page.models.clone();
        let place = self.place;
        let (model, effort) = (self.model.clone(), self.effort.clone());
        let choose = arrow("slack-effort", "Choose reasoning effort", page.busy, cx)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                let choice = models.read(cx).at(place).choice(&text(&model, cx));
                let now = text(&effort, cx);
                let now = (!now.is_empty()).then_some(now.as_str());
                let effort = effort.clone();
                effort_menu(menu, choice, now, true, move |level, window, cx| {
                    effort.update(cx, |field, cx| {
                        field.replace_all(level.unwrap_or_default(), window, cx)
                    });
                })
            });
        let input = Input::new(&self.effort).suffix(choose).disabled(page.busy);
        labeled("Reasoning effort", input)
    }

    fn option_fields(&self, status: &Status, page: &Integrations, cx: &Cx) -> Div {
        let busy = page.busy;
        let checkout = self.has_branch(cx);
        let pair = || h_flex().items_end().gap(px(12.));
        let model = self.model_field(page, cx).flex_1();
        let effort = self.effort_field(page, cx).flex_1();
        let idle = field("Thread timeout (minutes)", &self.idle, busy).flex_1();
        // With nothing to check out there is no branch to start from.
        let (first, second) = match checkout {
            true => {
                let branch = field("Default branch", &self.branch, busy).flex_1();
                (
                    pair().child(branch).child(model),
                    pair().child(idle).child(effort),
                )
            }
            false => (pair().child(model).child(effort), pair().child(idle)),
        };
        let head = (checkout && self.place == Place::Here).then(|| {
            note(
                "HEAD is the commit you have checked out, without uncommitted changes. Each run \
                 gets its own worktree.",
                cx,
            )
        });
        let code = toggle(
            "slack-code",
            "Enable Slack Code",
            "Send !code in your DMs to work in a channel of its own. Its members can see the diff.",
            self.code,
            busy,
            |editor, on| editor.code = on,
            cx,
        );
        let forget = status.has_user_token.then(|| {
            let forget = toggle(
                "remove-slack-user",
                "Remove the saved user token",
                "",
                self.remove_user,
                busy,
                |editor, on| editor.remove_user = on,
                cx,
            );
            settings::rows([forget], cx)
        });
        v_flex()
            .gap(px(16.))
            .child(v_flex().gap(px(6.)).child(first).children(head))
            .child(v_flex().gap(px(6.)).child(second).child(note(
                "A thread that has been quiet for this long starts a new run with the next request.",
                cx,
            )))
            .child(settings::rows(
                self.drafts(page, cx).into_iter().chain([code]),
                cx,
            ))
            .child(
                field("User token for !search", &self.user, busy || self.remove_user)
                    .child(note(
                        "Optional. Add the search:read.public user scope to the app, install it \
                         again and copy the User OAuth Token.",
                        cx,
                    ))
                    .children(forget),
            )
    }

    /// Without its account a run could not start.
    fn sign_in(&self, page: &Integrations, cx: &Cx) -> Option<Div> {
        let provider = Provider::for_model(&text(&self.model, cx));
        let place = match self.place {
            Place::Here => "on this Mac",
            Place::Cloud => "on the server",
        };
        (!page.signed_in(provider)).then(|| {
            theme::notice(
                Icon::new(IconName::TriangleAlert),
                cx.theme().warning,
                format!(
                    "Sign in to {} {place} before you start a run.",
                    provider.name()
                ),
                cx,
            )
        })
    }

    /// A project's own works on what the project has.
    fn of_project(&self, project: &Listing, busy: bool, cx: &Cx) -> Div {
        let (title, repos) = (project.title(), self.repos.read(cx));
        let names: Vec<_> = repos.selected.iter().map(|id| repos.name(id)).collect();
        let what = match self.place {
            Place::Here => "folder",
            Place::Cloud => "GitHub repository",
        };
        let works = match names.is_empty() {
            true => format!(
                "“{title}” has no {what} that runs from Slack can work on, so each starts in an \
                 empty folder. You can attach one later on the project’s Workspaces tab."
            ),
            false => format!(
                "Runs started from this Slack automatically use the workspaces of “{title}”: {}.",
                names.join(", ")
            ),
        };
        let about = match self.conversation {
            true => {
                "The conversation can check on runs and start more. To pick a repository yourself, \
                 choose New run in Slack Home."
            }
            false => {
                "Each new DM starts a separate run. To talk about the whole project, choose \
                 Project conversation in Slack Home."
            }
        };
        let works_row = settings::row()
            .child(settings::lane(theme::icon(
                match self.place {
                    Place::Here => Extra::Folder,
                    Place::Cloud => Extra::FolderGit2,
                },
                cx,
            )))
            .child(settings::words(
                match names.is_empty() {
                    true => "Project workspaces (none yet)".into(),
                    false => format!("Project workspaces ({})", names.len()),
                },
                works,
                cx,
            ));
        let conversation = toggle(
            "slack-conversation",
            "Send my DMs to the project conversation",
            about,
            self.conversation,
            busy,
            |editor, on| editor.conversation = on,
            cx,
        );
        settings::rows([works_row, conversation], cx)
    }

    fn repositories(&self, busy: bool, cx: &Cx) -> Div {
        if let Some(project) = &self.project {
            return self.of_project(project, busy, cx);
        }
        let none = self.repos.read(cx).selected.is_empty();
        v_flex()
            .gap(px(8.))
            .children(none.then(|| {
                note(
                    "Repositories are optional. Each run starts in an empty folder. You can ask \
                     it to clone a repository in your Slack message.",
                    cx,
                )
            }))
            .child(self.repos.clone())
    }

    fn work(&self, page: &Integrations, status: &Status, cx: &Cx) -> Div {
        let channels = self.channels.read(cx);
        let in_channels = match channels.selected.as_slice() {
            [] => "It answers in your DMs either way".into(),
            [only] => channels.name(only),
            more => format!("{} channels", more.len()).into(),
        };
        let branch = text(&self.branch, cx);
        let start = match self.place {
            _ if !self.has_branch(cx) => "Runs start".into(),
            Place::Here if branch == "HEAD" => "Runs start from your current commit".into(),
            _ => format!("Runs start from {branch}"),
        };
        let effort = Some(text(&self.effort, cx)).filter(|effort| !effort.is_empty());
        let model = page.model_name(self.place, &text(&self.model, cx), effort.as_deref(), cx);
        let channels = disclosure(
            "slack-channels",
            "Also use it in channels",
            in_channels,
            self.show_channels,
            |editor| &mut editor.show_channels,
            cx,
        );
        let options = disclosure(
            "slack-options",
            "More options",
            format!("{start} with {model}").into(),
            self.show_options,
            |editor| &mut editor.show_options,
            cx,
        );
        v_flex()
            .gap(px(12.))
            .child(self.repositories(page.busy, cx))
            .children(self.sign_in(page, cx))
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(channels)
                    .when(self.show_channels, |part| {
                        part.child(note(CHANNELS, cx))
                            .child(self.channel_fields(page, cx))
                    }),
            )
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(options)
                    .when(self.show_options, |part| {
                        part.child(self.option_fields(status, page, cx))
                    }),
            )
    }

    /// All there is to change about a saved connection.
    fn form(&self, page: &Integrations, status: &Status, cx: &Cx) -> Div {
        let (work, about) = match self.place {
            Place::Here => ("Folders", "Slack on this Mac"),
            Place::Cloud => ("Repositories", "Slack on your server"),
        };
        let (work, whose) = match &self.project {
            Some(project) => ("Project", format!(" for “{}”", project.title())),
            None => (work, String::new()),
        };
        let about = format!("{about}{whose}, in the {} workspace.", status.workspace);
        let heading: SharedString = match &self.project {
            Some(project) => format!("Slack settings for “{}”", project.title()).into(),
            None => "Slack settings".into(),
        };
        let tokens = disclosure(
            "slack-tokens",
            "Replace tokens",
            SharedString::default(),
            self.show_tokens,
            |editor| &mut editor.show_tokens,
            cx,
        );
        settings::pane(heading, about, None, cx)
            .child(settings::section(work, "", None, cx).child(self.repositories(page.busy, cx)))
            .child(
                settings::section("Channels", CHANNELS, None, cx)
                    .child(self.channel_fields(page, cx)),
            )
            .child(
                settings::section("New runs", "", None, cx)
                    .children(self.sign_in(page, cx))
                    .child(self.option_fields(status, page, cx)),
            )
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(tokens)
                    .when(self.show_tokens, |part| {
                        part.child(note(
                            "Leave a field empty to keep its saved token. To use another app, \
                             workspace or owner, disconnect first.",
                            cx,
                        ))
                        .child(field("App token", &self.app, page.busy))
                        .child(field("Bot token", &self.bot, page.busy))
                    }),
            )
    }

    fn steps(&self, at: Step, page: &Integrations, status: &Status, cx: &Cx) -> Div {
        let place_label = match self.place {
            Place::Here => "This Mac",
            Place::Cloud => "Cloud",
        };
        let heading: SharedString = match &self.project {
            Some(project) => format!("Connect Slack for “{}”", project.title()).into(),
            None => "Connect Slack".into(),
        };
        let about = match self.place {
            Place::Here => {
                format!(
                    "{place_label} · Nothing is saved until the last step, and then in a file \
                     only your user account can read."
                )
            }
            Place::Cloud => {
                format!(
                    "{place_label} · Nothing is saved until the last step. Your server keeps the \
                     tokens encrypted."
                )
            }
        };
        let rows = Step::ALL.map(|step| {
            let body = (step == at).then(|| {
                let body = match step {
                    Step::Create => self.create(page, cx),
                    Step::App => self.app_token(page.busy, cx),
                    Step::Bot => self.bot_token(page.busy, cx),
                    Step::Owner => self.yourself(cx),
                    Step::Work => self.work(page, status, cx),
                };
                // What went wrong is said here, beside the field.
                let problem = page.problem.clone().filter(|_| step != Step::Work);
                body.children(problem.map(|why| note(why, cx).text_color(cx.theme().danger)))
            });
            self.row(step, at, body, page.busy, cx)
        });
        // The steps are one list, so they are closer to what is over them.
        settings::pane(heading, about, None, cx)
            .gap(px(20.))
            .child(v_flex().children(rows))
    }

    pub(super) fn render(&self, page: &Integrations, cx: &Cx) -> Div {
        let Some(status) = &page.current().status else {
            return div();
        };
        let parts = match self.step {
            Some(at) => self.steps(at, page, status, cx),
            None => self.form(page, status, cx),
        };
        let next = match self.step {
            Some(Step::Create) => "I already have an app",
            Some(Step::Bot | Step::Owner) if page.busy => "Checking…",
            Some(Step::Bot) if self.check.is_none() => "Check tokens",
            Some(Step::App | Step::Bot | Step::Owner) => "Next",
            Some(Step::Work) if page.busy => "Connecting…",
            Some(Step::Work) => "Connect Slack",
            None if page.busy => "Saving…",
            None => "Save changes",
        };
        let said = if page.available() {
            // The other steps say it themselves.
            let here = matches!(self.step, Some(Step::Work) | None);
            let problem = page.problem.clone().filter(|_| here);
            problem.map(|why| {
                let icon = Icon::new(IconName::CircleAlert);
                theme::notice(icon, cx.theme().danger, why, cx)
            })
        } else {
            Some(note("Waiting for your cloud server…", cx))
        };
        let cancel = Button::new("cancel-slack")
            .small()
            .ghost()
            .label("Cancel")
            .disabled(page.busy)
            .on_click(cx.listener(|this, _, window, cx| this.close_form(window, cx)));
        let next = Button::new("next-slack")
            .small()
            .map(|button| match self.step {
                // Creating the app is the way most people go on.
                Some(Step::Create) => button.outline(),
                _ => button.primary(),
            })
            .label(next)
            .disabled(page.busy || !page.available())
            .on_click(cx.listener(|this, _, window, cx| this.next(window, cx)));
        let bar = h_flex()
            .w_full()
            .gap(px(16.))
            .child(div().flex_1().min_w_0().children(said))
            .child(h_flex().flex_none().gap(px(8.)).child(cancel).child(next));
        let parts = settings::scroll("slack-form", &page.scroll, parts);
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().child(parts))
            .child(settings::footer(bar, cx))
    }

    fn row(&self, step: Step, at: Step, body: Option<Div>, busy: bool, cx: &Cx) -> Div {
        let theme = cx.theme();
        let (done, open) = (step < at, step == at);
        let (line, ink) = match open {
            true => (theme.foreground, theme.foreground),
            false => (theme.border, theme.muted_foreground),
        };
        let mark = h_flex()
            .flex_none()
            .justify_center()
            .size(px(20.))
            .rounded_full()
            .border_1()
            .border_color(line)
            .text_size(theme::SMALL)
            .text_color(ink)
            .map(|mark| match done {
                true => mark.child(theme::icon(IconName::Check, cx)),
                false => mark.child((step as usize + 1).to_string()),
            });
        let last = step == Step::Work;
        let rail = (!last).then(|| div().flex_1().w_px().my(px(2.)).bg(theme.border));
        let set_to: Option<SharedString> = match step {
            _ if !done => None,
            Step::Bot => self
                .check
                .as_ref()
                .map(|check| format!("In {}", check.workspace).into()),
            Step::Owner => match &self.check {
                Some(check) if self.chosen_owner(cx).as_ref() == Some(&check.owner) => {
                    Some(check.owner_name.clone().into())
                }
                _ => {
                    let owner = self.owner.read(cx);
                    owner.selected.first().map(|id| owner.name(id))
                }
            },
            _ => None,
        };
        let again = done.then(|| {
            Button::new(("slack-step", step as usize))
                .xsmall()
                .ghost()
                // So that its text ends where the fields do.
                .mr(px(-4.))
                .text_color(theme.muted_foreground)
                .label(match step {
                    Step::Create => "Show",
                    _ => "Change",
                })
                .accessibility_label(format!("Go back to: {}", step.title()))
                .disabled(busy)
                .on_click(cx.listener(move |this, _, window, cx| this.show(step, window, cx)))
        });
        let title = div()
            .flex_none()
            .text_sm()
            .map(|title| match open {
                true => title.text_size(px(15.)).font_semibold(),
                false => title.text_color(theme.muted_foreground),
            })
            .child(step.title());
        let title = h_flex()
            .h(px(20.))
            .gap(px(8.))
            .child(title)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_right()
                    .text_sm()
                    .children(set_to),
            )
            .children(again);
        let room = match step {
            Step::Work => 0.,
            _ if open => 20.,
            _ => 10.,
        };
        h_flex()
            .w_full()
            .items_stretch()
            .gap(px(12.))
            .child(
                v_flex()
                    .flex_none()
                    .items_center()
                    .child(mark)
                    .children(rail),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(10.))
                    .pb(px(room))
                    .child(title)
                    .children(body),
            )
    }
}

/// Instructions, in which `*what to look for in Slack*` stands out.
pub(super) fn guide(words: &'static str, cx: &App) -> Div {
    let mut shown = String::new();
    let mut marked = Vec::new();
    for (at, part) in words.split('*').enumerate() {
        let start = shown.len();
        shown.push_str(part);
        if at % 2 == 1 {
            let style = HighlightStyle {
                color: Some(cx.theme().foreground),
                font_weight: Some(FontWeight::MEDIUM),
                ..HighlightStyle::default()
            };
            marked.push((start..shown.len(), style));
        }
    }
    div()
        .text_sm()
        .line_height(px(20.))
        .text_color(cx.theme().muted_foreground)
        .child(StyledText::new(shown).with_highlights(marked))
}

fn note(text: impl Into<SharedString>, cx: &App) -> Div {
    theme::note(cx).line_height(px(17.)).child(text.into())
}

pub(super) fn field(label: &'static str, state: &Field, disabled: bool) -> Div {
    labeled(label, Input::new(state).disabled(disabled))
}

fn labeled(label: &'static str, input: Input) -> Div {
    settings::field(label).child(input.aria_label(label))
}

fn arrow(id: &'static str, label: &'static str, disabled: bool, cx: &App) -> Button {
    Button::new(id)
        .small()
        .ghost()
        .icon(theme::icon(IconName::ChevronDown, cx))
        .accessibility_label(label)
        .tooltip(label)
        .disabled(disabled)
}

/// A part that is closed until it is wanted, and says what it is set to.
fn disclosure(
    id: &'static str,
    label: &'static str,
    set_to: SharedString,
    shown: bool,
    part: fn(&mut Editor) -> &mut bool,
    cx: &Cx,
) -> Div {
    let chevron = if shown {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    h_flex()
        .gap(px(8.))
        .child(
            Button::new(id)
                .small()
                .ghost()
                // Its icon starts where the column does.
                .ml(px(-8.))
                .icon(theme::icon(chevron, cx))
                .label(label)
                .aria_expanded(shown)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(cx, |editor| {
                        let shown = part(editor);
                        *shown = !*shown;
                    });
                })),
        )
        .children((!shown).then(|| theme::note(cx).flex_1().min_w_0().truncate().child(set_to)))
}

/// Opens a page in the browser.
fn open(id: &'static str, label: &'static str) -> Button {
    Button::new(id)
        .small()
        .icon(Icon::new(IconName::ExternalLink).xsmall())
        .label(label)
}

/// Something to turn on or off, what that does, and the switch at the end.
fn toggle(
    id: &'static str,
    label: &'static str,
    about: &'static str,
    on: bool,
    disabled: bool,
    change: fn(&mut Editor, bool),
    cx: &Cx,
) -> Div {
    let switch = Switch::new(id)
        .small()
        .accessibility_label(label)
        .checked(on)
        .disabled(disabled)
        .on_change(cx.listener(move |this, on: &bool, _, cx| {
            this.change(cx, |editor| change(editor, *on));
        }));
    settings::row()
        .child(settings::words(label, about, cx))
        .child(switch)
}

#[cfg(test)]
mod tests {
    use super::{
        Config, Place, Status, app_name, create_link, initial, install_link, manifest, token,
    };

    #[test]
    fn head_is_only_the_default_for_new_local_connections() {
        let mut status = Status::default();
        assert_eq!(initial(&status, Place::Here).branch, "HEAD");
        assert_eq!(initial(&status, Place::Cloud).branch, "main");
        let saved = Config {
            branch: "stable".into(),
            commanders: vec!["U2".into()],
            code: true,
            ..Config::default()
        };
        status.config = Some(saved.clone());
        let local = initial(&status, Place::Here);
        assert_eq!(local.branch, "stable");
        assert!(local.commanders.is_empty());
        assert!(local.code);
        assert_eq!(initial(&status, Place::Cloud), saved);
    }

    #[test]
    fn a_second_app_is_told_apart_by_a_name_that_slack_takes() {
        for (project, place, name) in [
            (None, Place::Here, "gratefulagents-mac"),
            (None, Place::Cloud, "gratefulagents-cloud"),
            (Some("Web & Apps"), Place::Here, "gratefulagents-web-apps"),
            (Some("Überblick 2"), Place::Here, "gratefulagents-2"),
            (Some("日本"), Place::Here, "gratefulagents-project"),
            (
                Some("The whole platform for everything else"),
                Place::Cloud,
                "gratefulagents-the-whole-platform",
            ),
        ] {
            assert_eq!(app_name(project, place), name);
            assert!(name.len() <= 35);
        }
    }

    #[test]
    fn the_link_fills_in_the_whole_app_under_its_own_name() {
        let link = create_link(&manifest("gratefulagents-mac", false));
        assert!(link.starts_with("https://api.slack.com/apps?new_app=1&manifest_yaml=display"));
        // Browsers and Slack accept this much. A comment would be cut at its #.
        assert!(link.len() < 8000 && !link.contains([' ', '\n', '#']));
        for part in [
            "%20%20name%3A%20gratefulagents-mac%0A",
            "display_name%3A%20gratefulagents-mac%0A",
            "socket_mode_enabled%3A%20true",
            "-%20chat%3Awrite%0A",
            "-%20app_home_opened%0A",
        ] {
            assert!(link.contains(part), "{part}");
        }
        assert!(!link.contains("connections%3Awrite"));
        assert!(!link.contains("user_events") && !link.contains("mpim"));
        let drafts = create_link(&manifest("gratefulagents", true));
        assert!(drafts.len() < 8000);
        assert!(drafts.contains("user_events%3A%0A") && drafts.contains("message.mpim"));
        assert!(drafts.contains("user%3A%0A") && drafts.contains("mpim%3Ahistory"));
        assert!(!drafts.contains("search%3Aread"));
    }

    #[test]
    fn tokens_are_told_apart_and_only_an_app_id_goes_in_a_link() {
        assert!(token("xapp-1-A1-2-fake", "xapp-").is_ok());
        let mixed = token("xoxb-fake", "xapp-").unwrap_err();
        assert!(mixed.contains("a bot token") && !mixed.contains("fake"));
        assert!(token("secret", "xoxb-").is_err_and(|why| !why.contains("secret")));
        assert!(token("", "xoxb-").is_err());
        assert_eq!(
            install_link("xapp-1-A012B-345-fake"),
            "https://api.slack.com/apps/A012B/oauth"
        );
        for unknown in ["xapp-fake", "xapp-1-a/../b-2", ""] {
            assert_eq!(install_link(unknown), "https://api.slack.com/apps");
        }
    }
}
