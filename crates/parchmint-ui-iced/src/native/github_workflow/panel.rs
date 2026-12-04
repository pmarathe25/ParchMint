use super::*;
use crate::components::StatusKind;
use iced::widget::{Id, column, rule};

struct Panel<'a> {
    title: &'static str,
    lead: Column<'a, Message>,
    body: Column<'a, Message>,
    footer: Row<'a, Message>,
    body_height: f32,
    tall_body: bool,
}

impl Panel<'_> {
    fn new(title: &'static str, body_height: f32) -> Self {
        Self {
            title,
            lead: column![].spacing(SPACING_12),
            body: column![].spacing(SPACING_12),
            footer: row![].spacing(SPACING_8).align_y(iced::Center),
            body_height,
            tall_body: false,
        }
    }
}

impl NativeDesktop {
    pub(in crate::native) fn github_panel(
        &self,
        window: window::Id,
    ) -> Option<Element<'_, Message>> {
        let dialog = self.github.dialogs.get(&window)?;
        let theme = ParchMintTheme::new(self.appearance);
        let enabled = dialog.job.is_none();
        let can_close = dialog.job.as_ref().is_none_or(|job| job.can_cancel);
        let status =
            (dialog.mode == Mode::Manage).then(|| self.github_status(window).unwrap_or_default());
        let button = |label, kind, action| {
            action_button(theme, window, label, kind, enabled.then_some(action))
        };
        let close = |label| {
            action_button(
                theme,
                window,
                label,
                ButtonKind::Secondary,
                can_close.then_some(Action::Close),
            )
        };
        let mut panel = if let Some(authorization) = &dialog.authorization {
            authorization_panel(theme, window, dialog, authorization, can_close)
        } else {
            match dialog.mode {
                Mode::Connect | Mode::Open => picker_panel(
                    theme,
                    window,
                    dialog,
                    self.callbacks.github_creation_url().is_some(),
                ),
                Mode::Manage
                    if dialog.review.is_some() && dialog.picker_page != PickerPage::Connection =>
                {
                    review_panel(theme, window, dialog)
                }
                Mode::Manage => self.github_manage_panel(theme, window, dialog, status.as_ref()?),
                Mode::Background => Panel::new("GitHub Sync", 0.0),
                Mode::Recovery => {
                    let mut panel = Panel::new("Reopen project to finish syncing", 80.0);
                    panel.body = panel.body.push(body_text(
                        "ParchMint will apply the saved GitHub version when you reopen this project.",
                    ));
                    panel.footer = panel.footer.push(fill()).push(button(
                        "Close project",
                        ButtonKind::Primary,
                        Action::CloseAnyway,
                    ));
                    panel
                }
                Mode::Originals => {
                    let mut panel = Panel::new("Original versions", 96.0);
                    if let Some(originals) = dialog.originals {
                        for (label, checkpoint) in [
                            ("Published version", originals.published),
                            ("Other draft", originals.draft),
                        ] {
                            panel.body = panel.body.push(item_button(
                                theme,
                                window,
                                Icon::History,
                                label.to_owned(),
                                false,
                                true,
                                enabled.then_some(Action::SelectOriginal(checkpoint)),
                            ));
                        }
                    }
                    panel.footer = panel.footer.push(fill()).push(close("Close"));
                    panel
                }
                Mode::WarnClose => {
                    let mut panel = Panel::new("GitHub Sync is pending", 64.0);
                    panel.body = panel.body.push(body_text(
                        "Your other computer may still see an older version. ParchMint will retry on the next launch.",
                    ));
                    panel.footer =
                        panel
                            .footer
                            .push(fill())
                            .push(close("Keep working"))
                            .push(button(
                                "Close project anyway",
                                ButtonKind::Primary,
                                Action::CloseAnyway,
                            ));
                    panel
                }
            }
        };
        let mut heading = column![components::page_title(panel.title)].spacing(SPACING_12);
        if let Some(job) = &dialog.job {
            heading = heading.push(body_text(job.activity).color(theme.palette().saving));
        }
        heading = heading.push(panel.lead);
        if let Some(error) = &dialog.error
            && !matches!(&status, Some(GitHubSyncStatus::Paused(message))
                if message == error && dialog.authorization.is_none() && !dialog.confirm_disconnect)
        {
            panel.body =
                column![feedback(theme, StatusKind::Error, error), panel.body].spacing(SPACING_12);
            panel.body_height = (panel.body_height + 72.0).min(440.0);
        }
        let mut surface = column![heading].spacing(SPACING_16);
        if panel.body_height > 0.0 {
            surface = surface.push(
                container(crate::scroll_gate::smooth(
                    scrollable(panel.body.width(Length::Fill).padding(iced::Padding {
                        right: SPACING_8,
                        ..iced::Padding::ZERO
                    }))
                    .height(if panel.tall_body {
                        Length::Fill
                    } else {
                        Length::Shrink
                    }),
                ))
                .max_height(panel.body_height),
            );
        }
        if dialog.mode != Mode::Background {
            surface = surface.push(
                column![divider(theme), panel.footer.width(Length::Fill),].spacing(SPACING_12),
            );
        }
        let review = dialog.review.is_some()
            && dialog.authorization.is_none()
            && dialog.picker_page != PickerPage::Connection;
        let card = container(surface)
            .width(if review { 760 } else { 580 })
            .max_height(if review { 640 } else { 570 })
            .padding(SPACING_24)
            .style(move |_| {
                components::surface(theme, components::Surface::Dialog, Interaction::Rest)
            });
        let backdrop = container(Space::new())
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| iced::widget::container::Style {
                background: Some(theme.palette().scrim.scale_alpha(0.4).into()),
                ..Default::default()
            });
        Some(
            stack![
                iced::widget::opaque(backdrop),
                container(iced::widget::opaque(card))
                    .center(Length::Fill)
                    .padding(SPACING_16),
            ]
            .into(),
        )
    }

    fn github_manage_panel<'a>(
        &self,
        theme: ParchMintTheme,
        window: window::Id,
        dialog: &'a Workflow,
        status: &GitHubSyncStatus,
    ) -> Panel<'a> {
        let enabled = dialog.job.is_none();
        let button = |label, kind, action| {
            action_button(theme, window, label, kind, enabled.then_some(action))
        };
        let repository = self.github_connected_repository(window);
        if dialog.confirm_disconnect {
            let mut panel = Panel::new("Disconnect GitHub?", 80.0);
            let explanation = match repository {
                Some(repository) => format!(
                    "Disconnecting stops sync with {}. Both copies stay available.",
                    repository.full_name
                ),
                None => "Disconnecting stops sync. Both copies stay available.".into(),
            };
            panel.body = panel.body.push(body_text(explanation));
            panel.footer = panel
                .footer
                .push(fill())
                .push(button(
                    "Cancel",
                    ButtonKind::Secondary,
                    Action::CancelDisconnect,
                ))
                .push(button(
                    "Disconnect GitHub",
                    ButtonKind::Destructive,
                    Action::Disconnect,
                ));
            return panel;
        }
        if dialog.picker_page == PickerPage::Connection {
            let mut panel = Panel::new("Connection options", 110.0);
            if let Some(repository) = repository {
                panel.body = panel.body.push(repository_summary(repository.full_name));
            } else {
                panel.body_height = 50.0;
            }
            panel.body = panel.body.push(
                row![
                    button("Sign in again", ButtonKind::Secondary, Action::Authorize),
                    button(
                        "Disconnect…",
                        ButtonKind::Secondary,
                        Action::ConfirmDisconnect
                    ),
                ]
                .spacing(SPACING_8),
            );
            panel.footer = panel.footer.push(fill()).push(button(
                "Back to sync",
                ButtonKind::Secondary,
                Action::BackToSync,
            ));
            return panel;
        }
        let mut panel = Panel::new("GitHub Sync", 88.0);
        let (label, color) = match status {
            GitHubSyncStatus::Disconnected => {
                ("GitHub disconnected", theme.palette().secondary_text)
            }
            GitHubSyncStatus::SavedOnDevice => {
                ("Saved on this device", theme.palette().secondary_text)
            }
            GitHubSyncStatus::Syncing => ("Syncing", theme.palette().saving),
            GitHubSyncStatus::Synced if self.github_has_unsaved_edits(window) => {
                ("Unsaved local changes", theme.palette().secondary_text)
            }
            GitHubSyncStatus::Synced => ("Synced", theme.palette().success),
            GitHubSyncStatus::IncomingChanges => {
                ("GitHub update available", theme.palette().saving)
            }
            GitHubSyncStatus::AutomaticMergeReady => {
                ("GitHub changes ready to combine", theme.palette().saving)
            }
            GitHubSyncStatus::Paused(_) => ("Sync paused", theme.palette().warning),
            GitHubSyncStatus::RecoveryRequired(_) => {
                ("Reopen to finish GitHub Sync", theme.palette().warning)
            }
            GitHubSyncStatus::ReviewRequired {
                both_drafts_backed_up: true,
            } => ("Both drafts backed up", theme.palette().secondary_text),
            GitHubSyncStatus::ReviewRequired {
                both_drafts_backed_up: false,
            } => ("Draft backup pending", theme.palette().warning),
        };
        let mut summary = column![body_text(label).color(color)].spacing(SPACING_4);
        if let Some(repository) = repository {
            summary = column![heading_text(repository.full_name), summary].spacing(SPACING_4);
        }
        panel.body = panel.body.push(
            row![icon_sized(Icon::Project, 20), summary]
                .spacing(SPACING_12)
                .align_y(iced::Center),
        );
        if let GitHubSyncStatus::Paused(detail) | GitHubSyncStatus::RecoveryRequired(detail) =
            status
        {
            panel.body = panel
                .body
                .push(body_text(detail.clone()).color(theme.palette().secondary_text));
            panel.body_height += 104.0;
        }
        if status != &GitHubSyncStatus::Disconnected
            && !matches!(status, GitHubSyncStatus::RecoveryRequired(_))
        {
            panel.footer = panel.footer.push(navigation_button(
                theme,
                window,
                "Connection options",
                enabled.then_some(Action::ShowConnectionOptions),
            ));
        }
        let can_close = dialog.job.as_ref().is_none_or(|job| job.can_cancel);
        panel.footer = panel.footer.push(fill()).push(action_button(
            theme,
            window,
            "Close",
            ButtonKind::Secondary,
            can_close.then_some(Action::Close),
        ));
        match status {
            GitHubSyncStatus::Disconnected | GitHubSyncStatus::RecoveryRequired(_) => {}
            GitHubSyncStatus::ReviewRequired {
                both_drafts_backed_up,
            } => {
                if !both_drafts_backed_up {
                    panel.footer =
                        panel
                            .footer
                            .push(button("Sync now", ButtonKind::Secondary, Action::Sync));
                }
                panel.footer = panel.footer.push(button(
                    "Review changes",
                    ButtonKind::Primary,
                    Action::Review,
                ));
            }
            GitHubSyncStatus::IncomingChanges => {
                panel.footer = panel.footer.push(button(
                    "Apply update",
                    ButtonKind::Primary,
                    Action::ApplyPrepared,
                ));
            }
            GitHubSyncStatus::Paused(_) => {
                panel.footer =
                    panel
                        .footer
                        .push(button("Try again", ButtonKind::Primary, Action::Sync));
            }
            _ => {
                panel.footer =
                    panel
                        .footer
                        .push(button("Sync now", ButtonKind::Primary, Action::Sync));
            }
        }
        panel
    }
}

fn authorization_panel<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    dialog: &'a Workflow,
    authorization: &'a GitHubDeviceAuthorization,
    can_close: bool,
) -> Panel<'a> {
    let mut panel = Panel::new("Sign in to GitHub", 48.0);
    panel.lead = panel
        .lead
        .push(body_text("Enter this code in your browser."));
    let copy = crate::stationary_tooltip::tooltip(
        crate::focus::action(
            crate::HarnessTarget::GitHubCopyCode.id(),
            control(
                theme,
                window,
                ButtonKind::Secondary,
                container(icon_sized(Icon::Copy, 18)).center(Length::Fill),
                Some(Action::CopyCode),
            )
            .width(u32::from(CONTROL_HEIGHT))
            .padding(0),
            Some(Message::GitHub(window, Action::CopyCode)),
        ),
        container(components::muted_label("Copy code")).padding([SPACING_4, SPACING_8]),
        components::surface(theme, components::Surface::Elevated, Interaction::Rest),
    );
    panel.body = panel.body.push(
        row![
            text(&authorization.user_code)
                .font(Font::MONOSPACE)
                .size(24),
            copy,
        ]
        .spacing(SPACING_12)
        .align_y(iced::Center),
    );
    let enabled = dialog.job.is_none();
    if dialog.error.is_some() {
        panel.footer = panel.footer.push(action_button(
            theme,
            window,
            "Request new code",
            ButtonKind::Secondary,
            enabled.then_some(Action::Authorize),
        ));
    }
    panel.footer = panel
        .footer
        .push(fill())
        .push(action_button(
            theme,
            window,
            "Back",
            ButtonKind::Secondary,
            can_close.then_some(Action::CancelAuthorization),
        ))
        .push(action_button(
            theme,
            window,
            "Open GitHub",
            ButtonKind::Primary,
            enabled.then_some(Action::VerificationPage),
        ));
    panel
}

fn picker_panel(
    theme: ParchMintTheme,
    window: window::Id,
    dialog: &Workflow,
    can_create_in_browser: bool,
) -> Panel<'_> {
    let title = if dialog.mode == Mode::Connect {
        "Connect GitHub"
    } else {
        "Open from GitHub"
    };
    let enabled = dialog.job.is_none();
    let button =
        |label, kind, action| action_button(theme, window, label, kind, enabled.then_some(action));
    let back = |label| button(label, ButtonKind::Secondary, Action::BackToRepositories);
    let cancel = || {
        action_button(
            theme,
            window,
            "Cancel",
            ButtonKind::Secondary,
            dialog
                .job
                .as_ref()
                .is_none_or(|job| job.can_cancel)
                .then_some(Action::Close),
        )
    };
    if dialog.picker_page == PickerPage::Scope {
        let mut panel = Panel::new("What sync includes", 126.0);
        panel.body = panel.body
            .push(body_text("Saved project history syncs across computers, including your writing, research, and notes."))
            .push(body_text("App settings, assistant conversations, and unsaved drafts stay on this computer."));
        panel.footer = panel.footer.push(fill()).push(button(
            "Back",
            ButtonKind::Secondary,
            Action::ShowRepositoryOptions,
        ));
        return panel;
    }
    if let Some((repo, drafts)) = &dialog.selected {
        let mut panel = Panel::new(title, 112.0);
        panel.body = panel.body.push(repository_summary(repo.full_name.as_str()));
        if !drafts.is_empty() {
            panel.body = panel.body.push(disclosure(
                theme,
                window,
                "Recover a draft",
                dialog.show_drafts,
                enabled.then_some(Action::ToggleDrafts),
            ));
            if dialog.show_drafts {
                let mut rows = column![].spacing(SPACING_4);
                for draft in drafts {
                    rows = rows.push(item_button(
                        theme,
                        window,
                        Icon::History,
                        format!("Recover {}", draft.label),
                        false,
                        true,
                        enabled.then_some(Action::Restore(repo.id, Some(draft.checkpoint))),
                    ));
                }
                panel.body = panel.body.push(panel_surface(theme, rows));
                panel.body_height +=
                    (drafts.len().min(5) * (usize::from(CONTROL_HEIGHT) + 8)) as f32 + SPACING_24;
                panel.tall_body = drafts.len() > 2;
            }
        } else {
            panel.body_height = 76.0;
        }
        panel.footer = panel
            .footer
            .push(back("Back to repositories"))
            .push(fill())
            .push(cancel())
            .push(button(
                "Open published version",
                ButtonKind::Primary,
                Action::Restore(repo.id, None),
            ));
        return panel;
    }
    let repositories = match &dialog.repository_list {
        Some(GitHubRepositoryList::Repositories(repositories)) => repositories,
        None | Some(GitHubRepositoryList::SignInRequired) => {
            let mut panel = Panel::new(title, 0.0);
            let intro = if dialog.mode == Mode::Connect {
                "Sync this project across computers using a private repository."
            } else {
                "Open a local copy of a project backed up to GitHub."
            };
            panel.lead = panel.lead.push(body_text(intro));
            panel.footer = panel.footer.push(fill()).push(cancel());
            if matches!(
                dialog.repository_list,
                Some(GitHubRepositoryList::SignInRequired)
            ) {
                panel.footer = panel.footer.push(button(
                    "Sign in to GitHub",
                    ButtonKind::Primary,
                    Action::Authorize,
                ));
            } else if dialog.error.is_some() {
                panel.footer =
                    panel
                        .footer
                        .push(button("Retry", ButtonKind::Primary, Action::Load));
            }
            return panel;
        }
    };
    let back_from_setup = || {
        if dialog.mode == Mode::Connect && !repositories.is_empty() {
            button("Back", ButtonKind::Secondary, Action::ShowRepositoryOptions)
        } else {
            back("Back to repositories")
        }
    };
    match dialog.picker_page {
        PickerPage::Options => {
            let mut panel = Panel::new("Repository options", 156.0);
            for (icon, label, action) in [
                (Icon::Add, "New private repository…", Action::ShowCreation),
                (Icon::Link, "Repository access", Action::ShowAccess),
                (Icon::History, "What sync includes", Action::ShowScope),
            ] {
                panel.body = panel.body.push(item_button(
                    theme,
                    window,
                    icon,
                    label.to_owned(),
                    false,
                    true,
                    enabled.then_some(action),
                ));
            }
            panel.footer = panel.footer.push(fill()).push(back("Back to repositories"));
            panel
        }
        PickerPage::Create => {
            let mut panel = Panel::new("Create a private repository", 0.0);
            let can_submit = enabled && !dialog.name.trim().is_empty();
            panel.lead = panel.lead.push(
                column![
                    components::muted_label("Repository name"),
                    components::semantic_text_input("", &dialog.name)
                        .id(repository_name_id())
                        .on_input_maybe(
                            enabled.then_some(move |value| Message::GitHub(
                                window,
                                Action::Name(value)
                            ))
                        )
                        .on_submit_maybe(
                            can_submit.then_some(Message::GitHub(window, Action::CreatePrivate))
                        ),
                ]
                .spacing(SPACING_4),
            );
            if can_create_in_browser {
                panel.lead = panel.lead.push(external_button(
                    theme,
                    window,
                    "Create on GitHub",
                    enabled.then_some(Action::BrowserCreation),
                ));
            }
            panel.footer = panel
                .footer
                .push(back_from_setup())
                .push(fill())
                .push(action_button(
                    theme,
                    window,
                    "Create and connect",
                    ButtonKind::Primary,
                    can_submit.then_some(Action::CreatePrivate),
                ));
            panel
        }
        PickerPage::Access => {
            let mut panel = Panel::new("Repository access", 80.0);
            panel.body = panel.body.push(body_text(
                "Give ParchMint access to your private repository on GitHub, then refresh this list.",
            ));
            panel.body = panel.body.push(external_button(
                theme,
                window,
                "Grant repository access",
                enabled.then_some(Action::GrantAccess),
            ));
            panel.footer = panel
                .footer
                .push(back_from_setup())
                .push(fill())
                .push(button(
                    "Refresh repositories",
                    ButtonKind::Primary,
                    Action::Load,
                ));
            panel
        }
        PickerPage::Repositories => {
            let mut panel = Panel::new(title, 24.0);
            if dialog.mode == Mode::Connect && dialog.connect_selection.is_some() {
                panel.lead = panel.lead.push(body_text(
                    "Connecting uploads your saved project history to this repository.",
                ));
            }
            let show_search = repositories.len() > 4 || !dialog.search.is_empty();
            if show_search {
                panel.lead = panel.lead.push(
                    components::semantic_text_input("Find a repository", &dialog.search)
                        .on_input_maybe(enabled.then_some(move |value| {
                            Message::GitHub(window, Action::Search(value))
                        })),
                );
            }
            let query = dialog.search.trim().to_lowercase();
            let mut rows = column![].spacing(SPACING_4);
            let mut count = 0;
            for repo in repositories
                .iter()
                .filter(|repo| repository_matches(repo, &query))
            {
                count += 1;
                let action = if dialog.mode == Mode::Connect {
                    Action::Select(repo.id)
                } else {
                    Action::Inspect(repo.clone())
                };
                rows = rows.push(item_button(
                    theme,
                    window,
                    Icon::Project,
                    repo.full_name.clone(),
                    dialog.connect_selection == Some(repo.id),
                    dialog.mode == Mode::Open,
                    enabled.then_some(action),
                ));
            }
            if count == 0 {
                panel.body_height += 28.0;
                panel.body = panel.body.push(
                    body_text(if repositories.is_empty() {
                        "No private repositories are available to ParchMint."
                    } else {
                        "No repositories match your search."
                    })
                    .color(theme.palette().secondary_text),
                );
            } else {
                panel.body = panel.body.push(panel_surface(theme, rows));
            }
            panel.body_height += (count.min(7) * (usize::from(CONTROL_HEIGHT) + 4)) as f32;
            panel.tall_body = count > 4;
            if !repositories.is_empty() {
                let (label, action) = if dialog.mode == Mode::Connect {
                    ("Options", Action::ShowRepositoryOptions)
                } else {
                    ("Repository access", Action::ShowAccess)
                };
                panel.footer = panel.footer.push(navigation_button(
                    theme,
                    window,
                    label,
                    enabled.then_some(action),
                ));
            } else if dialog.mode == Mode::Connect {
                panel.footer = panel.footer.push(navigation_button(
                    theme,
                    window,
                    "New private repository…",
                    enabled.then_some(Action::ShowCreation),
                ));
            }
            panel.footer = panel.footer.push(fill()).push(cancel());
            if repositories.is_empty() {
                panel.footer = panel.footer.push(button(
                    "Grant access…",
                    ButtonKind::Primary,
                    Action::ShowAccess,
                ));
            } else if dialog.mode == Mode::Connect {
                panel.footer = panel.footer.push(action_button(
                    theme,
                    window,
                    "Connect repository",
                    ButtonKind::Primary,
                    (enabled && dialog.connect_selection.is_some())
                        .then_some(Action::ConnectSelected),
                ));
            }
            panel
        }
        PickerPage::Scope | PickerPage::Connection => {
            unreachable!("this page is handled before the picker")
        }
    }
}

fn review_panel<'a>(theme: ParchMintTheme, window: window::Id, dialog: &'a Workflow) -> Panel<'a> {
    let prepared = dialog
        .review
        .as_ref()
        .expect("review panel requires a review");
    let review = &prepared.review;
    let enabled = dialog.job.is_none();
    let button =
        |label, kind, action| action_button(theme, window, label, kind, enabled.then_some(action));
    let mut panel = Panel::new("Review changes", 275.0);
    if let Some(edit) = &dialog.combined_edit {
        panel.title = "Edit combined chapter";
        panel.body_height = 270.0;
        if let Some((item, chapters)) = review
            .items
            .iter()
            .zip(&prepared.chapters)
            .find(|(item, _)| item.key == edit.key)
        {
            let title = chapters
                .as_ref()
                .and_then(|versions| versions.iter().flatten().next())
                .map_or(item.title.as_str(), |chapter| chapter.title.as_str());
            panel.lead = panel.lead.push(heading_text(title));
        }
        panel.body = panel
            .body
            .push(components::muted_label("One paragraph per line."))
            .push(crate::harness_target::target(
                crate::HarnessTarget::GitHubCombinedChapter,
                text_editor(&edit.content)
                    .on_action(move |action| Message::GitHub(window, Action::EditCombined(action)))
                    .height(200)
                    .padding(SPACING_8)
                    .size(u32::from(UI_BODY.size))
                    .style(move |_, status| components::multiline_field_style(theme, status)),
            ));
        panel.footer = panel
            .footer
            .push(fill())
            .push(button(
                "Back to review",
                ButtonKind::Secondary,
                Action::Close,
            ))
            .push(button(
                "Save combined draft",
                ButtonKind::Primary,
                Action::SaveCombinedEdit,
            ));
        return panel;
    }
    if review.items.len() > 1 {
        panel.tall_body = true;
        panel.body_height = 440.0;
    }
    for (item, chapters) in review.items.iter().zip(&prepared.chapters) {
        let mut section = column![heading_text(&item.title)].spacing(SPACING_12);
        let chapters_at = |index: usize| chapters.as_ref().map(|sides| sides[index].as_slice());
        section = section.push(
            column![
                components::muted_label("Common base"),
                review_preview(theme, &item.title, &item.base, chapters_at(0)),
            ]
            .spacing(SPACING_4),
        );
        let version = |preview, choice, caption, provenance| {
            let selected = item.choice.as_ref() == Some(&choice);
            column![
                review_choice(
                    theme,
                    window,
                    caption,
                    Length::Fill,
                    selected,
                    enabled.then(|| Action::Choose(review.id.clone(), item.key.clone(), choice)),
                ),
                components::muted_label(provenance),
                preview,
            ]
            .spacing(SPACING_8)
            .width(Length::FillPortion(1))
        };
        section = section.push(
            row![
                version(
                    review_preview(theme, &item.title, &item.local, chapters_at(1)),
                    GitHubChoice::Local,
                    "Use this draft",
                    &review.local_label,
                ),
                version(
                    review_preview(theme, &item.title, &item.published, chapters_at(2)),
                    GitHubChoice::Published,
                    "Use published version",
                    &review.published_label,
                ),
            ]
            .spacing(SPACING_12),
        );
        if item.editable_chapter.is_some() {
            section = section.push(review_choice(
                theme,
                window,
                "Edit combined chapter",
                Length::Shrink,
                matches!(&item.choice, Some(GitHubChoice::EditedChapter(_))),
                enabled.then(|| Action::BeginCombinedEdit(item.key.clone())),
            ));
        }
        panel.body = panel.body.push(section);
    }
    panel.footer = panel.footer.push(
        components::muted_label(if review.both_drafts_backed_up {
            "Both drafts backed up"
        } else {
            "Draft backup pending"
        })
        .color(if review.both_drafts_backed_up {
            theme.palette().success
        } else {
            theme.palette().warning
        }),
    );
    if dialog.error.is_some() {
        panel.footer = panel.footer.push(navigation_button(
            theme,
            window,
            "Connection options",
            enabled.then_some(Action::ShowConnectionOptions),
        ));
    }
    panel.footer = panel.footer.push(fill()).push(action_button(
        theme,
        window,
        "Decide later",
        ButtonKind::Secondary,
        dialog
            .job
            .as_ref()
            .is_none_or(|job| job.can_cancel)
            .then_some(Action::Close),
    ));
    if review.both_drafts_backed_up {
        panel.footer = panel.footer.push(action_button(
            theme,
            window,
            "Apply review",
            ButtonKind::Primary,
            (enabled && review.items.iter().all(|item| item.choice.is_some()))
                .then(|| Action::Apply(review.id.clone())),
        ));
    } else {
        panel.footer = panel.footer.push(button(
            "Retry GitHub Sync",
            ButtonKind::Primary,
            Action::Sync,
        ));
    }
    panel
}

fn review_preview<'a>(
    theme: ParchMintTheme,
    item_title: &'a str,
    value: &'a str,
    chapters: Option<&'a [PreparedChapter]>,
) -> Element<'a, Message> {
    let mut content = column![].spacing(SPACING_8);
    if let Some(chapters) = chapters.filter(|chapters| !chapters.is_empty()) {
        for chapter in chapters {
            let title_in_heading = chapters.len() == 1
                && item_title
                    .strip_prefix(chapter.title.as_str())
                    .is_some_and(|suffix| matches!(suffix, "" | " — text and notes"));
            if !title_in_heading {
                content = content.push(heading_text(&chapter.title));
            }
            content = content.push(
                crate::iced_project_surface::semantic_preview(&chapter.semantic, theme)
                    .map(|_| Message::GitHubStatusTick),
            );
            if !chapter.notes.is_empty() {
                content = content
                    .push(components::muted_label("Notes"))
                    .push(body_text(&chapter.notes));
            }
        }
    } else {
        content = content.push(body_text(value));
    }
    container(crate::scroll_gate::smooth(
        iced::widget::scrollable(content).height(Length::Shrink),
    ))
    .max_height(112)
    .into()
}

fn review_choice<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    label: &'static str,
    width: Length,
    selected: bool,
    action: Option<Action>,
) -> Element<'a, Message> {
    let content = row![
        selection_indicator(theme, selected, action.is_some()),
        components::button_label(label),
    ]
    .spacing(SPACING_8)
    .align_y(iced::Center);
    let control = control(
        theme,
        window,
        ButtonKind::Secondary,
        content,
        action.clone(),
    )
    .width(width)
    .style(move |_, status| {
        let state = components::button_interaction(status, selected);
        let mut style = components::button_style(theme, ButtonKind::Secondary, state);
        if selected {
            style.background = Some(theme.palette().accent_subtle.into());
            style.border = style.border.width(1).color(theme.palette().accent);
        }
        style
    });
    crate::focus::action(
        Id::unique(),
        control,
        action.map(|action| Message::GitHub(window, action)),
    )
}

fn body_text<'a>(value: impl iced::widget::text::IntoFragment<'a>) -> iced::widget::Text<'a> {
    text(value)
        .size(u32::from(UI_BODY.size))
        .line_height(UI_BODY.line_height)
}

fn heading_text<'a>(value: impl iced::widget::text::IntoFragment<'a>) -> iced::widget::Text<'a> {
    text(value)
        .size(u32::from(UI_HEADING.size))
        .line_height(UI_HEADING.line_height)
        .font(Font {
            weight: font::Weight::Semibold,
            ..Font::with_name(UI_HEADING.family)
        })
}

fn fill() -> Space {
    Space::new().width(Length::Fill)
}

fn divider(theme: ParchMintTheme) -> rule::Rule<'static, Theme> {
    rule::horizontal(1).style(move |iced_theme| rule::Style {
        color: theme.palette().divider,
        ..rule::default(iced_theme)
    })
}

fn panel_surface<'a>(
    theme: ParchMintTheme,
    content: impl Into<Element<'a, Message>>,
) -> iced::widget::Container<'a, Message> {
    container(content)
        .width(Length::Fill)
        .padding(SPACING_12)
        .style(move |_| components::surface(theme, components::Surface::Panel, Interaction::Rest))
}

fn feedback<'a>(theme: ParchMintTheme, kind: StatusKind, message: &'a str) -> Element<'a, Message> {
    container(body_text(message))
        .width(Length::Fill)
        .padding([SPACING_8, SPACING_12])
        .style(move |_| components::status_style(theme, kind))
        .into()
}

fn repository_summary<'a>(
    repository: impl iced::widget::text::IntoFragment<'a>,
) -> Element<'a, Message> {
    row![icon_sized(Icon::Project, 20), heading_text(repository)]
        .spacing(SPACING_12)
        .align_y(iced::Center)
        .into()
}

fn control<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    kind: ButtonKind,
    content: impl Into<Element<'a, Message>>,
    action: Option<Action>,
) -> iced::widget::Button<'a, Message> {
    button(container(content).center_y(Length::Fill))
        .padding([SPACING_4, SPACING_12])
        .height(u32::from(if kind == ButtonKind::Quiet {
            COMPACT_CONTROL_HEIGHT
        } else {
            CONTROL_HEIGHT
        }))
        .on_press_maybe(action.map(|action| Message::GitHub(window, action)))
        .style(move |_, status| {
            components::button_style(theme, kind, components::button_interaction(status, false))
        })
}

fn action_content<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    kind: ButtonKind,
    content: impl Into<Element<'a, Message>>,
    action: Option<Action>,
) -> Element<'a, Message> {
    crate::focus::action(
        Id::unique(),
        control(theme, window, kind, content, action.clone()),
        action.map(|action| Message::GitHub(window, action)),
    )
}

fn action_button<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    label: &'static str,
    kind: ButtonKind,
    action: Option<Action>,
) -> Element<'a, Message> {
    action_content(theme, window, kind, components::button_label(label), action)
}

fn navigation_button<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    label: &'static str,
    action: Option<Action>,
) -> Element<'a, Message> {
    action_content(
        theme,
        window,
        ButtonKind::Quiet,
        row![
            components::button_label(label),
            icon_sized(Icon::ChevronRight, 14)
        ]
        .spacing(SPACING_4)
        .align_y(iced::Center),
        action,
    )
}

fn external_button<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    label: &'static str,
    action: Option<Action>,
) -> Element<'a, Message> {
    let tooltip =
        container(components::muted_label("Opens in your browser")).padding([SPACING_4, SPACING_8]);
    crate::stationary_tooltip::tooltip(
        action_content(
            theme,
            window,
            ButtonKind::Quiet,
            row![icon_sized(Icon::Link, 16), components::button_label(label)]
                .spacing(SPACING_8)
                .align_y(iced::Center),
            action,
        ),
        tooltip,
        components::surface(theme, components::Surface::Elevated, Interaction::Rest),
    )
}

fn disclosure<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    label: &'static str,
    expanded: bool,
    action: Option<Action>,
) -> Element<'a, Message> {
    action_content(
        theme,
        window,
        ButtonKind::Quiet,
        row![
            icon_sized(
                if expanded {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                },
                14
            ),
            components::button_label(label),
        ]
        .spacing(SPACING_8)
        .align_y(iced::Center),
        action,
    )
}

fn item_button<'a>(
    theme: ParchMintTheme,
    window: window::Id,
    icon: Icon,
    label: String,
    selected: bool,
    opens: bool,
    action: Option<Action>,
) -> Element<'a, Message> {
    let id = Id::unique();
    let mut item = row![icon_sized(icon, 18), body_text(label).width(Length::Fill)]
        .spacing(SPACING_12)
        .align_y(iced::Center);
    if opens {
        item = item.push(icon_sized(Icon::ChevronRight, 14));
    } else {
        item = item.push(selection_indicator(theme, selected, action.is_some()));
    }
    let row = button(item)
        .width(Length::Fill)
        .padding([SPACING_8, SPACING_12])
        .on_press_maybe(action.clone().map(|action| Message::GitHub(window, action)))
        .style(move |_, status| {
            let state = components::button_interaction(status, selected);
            let mut style = components::button_style(theme, ButtonKind::Quiet, state);
            if state != Interaction::Disabled {
                style.text_color = theme.palette().primary_text;
            } else if selected {
                style.background = Some(theme.palette().accent_subtle.into());
            }
            style
        });
    crate::focus::action(
        id,
        row,
        action.map(|action| Message::GitHub(window, action)),
    )
}

fn selection_indicator<'a>(
    theme: ParchMintTheme,
    selected: bool,
    enabled: bool,
) -> Element<'a, Message> {
    let palette = theme.palette();
    let ring = if selected {
        palette.accent
    } else if enabled {
        palette.secondary_text
    } else {
        palette.disabled_text
    };
    let dot =
        container(Space::new())
            .width(8)
            .height(8)
            .style(move |_| iced::widget::container::Style {
                background: selected.then_some(palette.accent.into()),
                border: iced::border::rounded(4),
                ..Default::default()
            });
    container(dot)
        .center(16)
        .style(move |_| iced::widget::container::Style {
            border: iced::border::rounded(8).width(1).color(ring),
            ..Default::default()
        })
        .into()
}
