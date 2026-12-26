use super::*;

pub(super) struct NativeMenu {
    pub(super) menu: Menu,
    pub(super) revision: u64,
    pub(super) flyout: Option<native::MenuFlyout>,
    pub(super) _revokers: Vec<windows_core::EventRevoker>,
}

pub(super) struct NativeCommandBarFlyout {
    pub(super) flyout: CommandBarFlyout,
    pub(super) revision: u64,
    native: native::CommandBarFlyout,
    _revokers: Vec<windows_core::EventRevoker>,
    images: Vec<ImageUse>,
}

/// A declared flyout attached to a button: the native object, what it shows, and the
/// subscription carrying `Closed` to the current `on_closed` callback.
pub(super) struct NativeFlyout {
    pub(super) value: native::Flyout,
    content: ObjectId,
    placement: FlyoutPlacement,
    constrain_to_root_bounds: bool,
    transient: bool,
    closed: Rc<RefCell<NativeCallbackEvent<Callback<()>>>>,
    _closed: windows_core::EventRevoker,
}

fn flyout_placement(placement: FlyoutPlacement) -> native::FlyoutPlacementMode {
    match placement {
        FlyoutPlacement::Top => native::FlyoutPlacementMode::Top,
        FlyoutPlacement::Bottom => native::FlyoutPlacementMode::Bottom,
        FlyoutPlacement::Left => native::FlyoutPlacementMode::Left,
        FlyoutPlacement::Right => native::FlyoutPlacementMode::Right,
        FlyoutPlacement::Full => native::FlyoutPlacementMode::Full,
        FlyoutPlacement::TopEdgeAlignedLeft => native::FlyoutPlacementMode::TopEdgeAlignedLeft,
        FlyoutPlacement::TopEdgeAlignedRight => native::FlyoutPlacementMode::TopEdgeAlignedRight,
        FlyoutPlacement::BottomEdgeAlignedLeft => {
            native::FlyoutPlacementMode::BottomEdgeAlignedLeft
        }
        FlyoutPlacement::BottomEdgeAlignedRight => {
            native::FlyoutPlacementMode::BottomEdgeAlignedRight
        }
        FlyoutPlacement::LeftEdgeAlignedTop => native::FlyoutPlacementMode::LeftEdgeAlignedTop,
        FlyoutPlacement::LeftEdgeAlignedBottom => {
            native::FlyoutPlacementMode::LeftEdgeAlignedBottom
        }
        FlyoutPlacement::RightEdgeAlignedTop => native::FlyoutPlacementMode::RightEdgeAlignedTop,
        FlyoutPlacement::RightEdgeAlignedBottom => {
            native::FlyoutPlacementMode::RightEdgeAlignedBottom
        }
        FlyoutPlacement::Auto => native::FlyoutPlacementMode::Auto,
    }
}

fn flyout_show_mode(transient: bool) -> native::FlyoutShowMode {
    if transient {
        native::FlyoutShowMode::Transient
    } else {
        native::FlyoutShowMode::Standard
    }
}

impl WinUiAdapter {
    pub(super) fn set_tooltip(
        &mut self,
        target: ObjectId,
        tooltip: Option<ObjectId>,
        placement: TooltipPlacement,
    ) -> Result<(), WinUiError> {
        if self.tooltip_owners.contains_key(&target) {
            return Err(WinUiError::StillOwned(target));
        }
        let target_element = self
            .ui_element(target)?
            .cast::<native::DependencyObject>()?;
        let tooltip_element = tooltip
            .map(|tooltip| {
                if tooltip == target || self.kind(tooltip)? != ObjectType::ToolTip {
                    return Err(WinUiError::InvalidObject(tooltip));
                }
                if self.owners.contains_key(&tooltip)
                    || self
                        .tooltip_owners
                        .get(&tooltip)
                        .is_some_and(|owner| *owner != target)
                {
                    return Err(WinUiError::StillOwned(tooltip));
                }
                self.ui_element(tooltip)
            })
            .transpose()?;
        if let Some(tooltip) = &tooltip_element {
            native::ToolTipService::SetToolTip(&target_element, tooltip)?;
        } else {
            native::ToolTipService::SetToolTip(&target_element, None::<&IInspectable>)?;
        }
        native::ToolTipService::SetPlacement(
            &target_element,
            match placement {
                TooltipPlacement::Top => native::PlacementMode::Top,
                TooltipPlacement::Bottom => native::PlacementMode::Bottom,
                TooltipPlacement::Left => native::PlacementMode::Left,
                TooltipPlacement::Right => native::PlacementMode::Right,
                TooltipPlacement::Mouse => native::PlacementMode::Mouse,
            },
        )?;
        if let Some((previous, _)) = self.tooltips.remove(&target) {
            self.tooltip_owners.remove(&previous);
        }
        if let Some(tooltip) = tooltip {
            self.tooltips.insert(target, (tooltip, placement));
            self.tooltip_owners.insert(tooltip, target);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn set_flyout(
        &mut self,
        target: ObjectId,
        content: Option<ObjectId>,
        placement: FlyoutPlacement,
        constrain_to_root_bounds: bool,
        transient: bool,
        on_closed: Option<Callback<()>>,
    ) -> Result<(), WinUiError> {
        if self.flyout_owners.contains_key(&target) {
            return Err(WinUiError::StillOwned(target));
        }
        let content_element = content
            .map(|content| {
                if content == target
                    || self.owners.contains_key(&content)
                    || self.tooltip_owners.contains_key(&content)
                    || self
                        .flyout_owners
                        .get(&content)
                        .is_some_and(|owner| *owner != target)
                    || self.content_dialog_owners.contains_key(&content)
                {
                    return Err(WinUiError::StillOwned(content));
                }
                self.ui_element(content)
            })
            .transpose()?;
        let handle = self
            .handles
            .get(&target)
            .ok_or(WinUiError::InvalidObject(target))?;
        if let Some(content) = content {
            let closed_queue = Rc::clone(&self.event_queue);
            if !self.flyouts.contains_key(&target) {
                let flyout = native::Flyout::new()?;
                // Both settings are read when the flyout opens, so apply them before the
                // first ShowAt: a popup becomes windowed only while it has never opened.
                let base: native::IFlyoutBase = flyout.cast()?;
                base.SetShouldConstrainToRootBounds(constrain_to_root_bounds)?;
                base.SetShowMode(flyout_show_mode(transient))?;
                match handle {
                    Handle::Generated(GeneratedHandle::Button(control)) => {
                        control.value.SetFlyout(&flyout)?;
                    }
                    Handle::Generated(GeneratedHandle::DropDownButton(control)) => {
                        control
                            .value
                            .cast::<native::IButton>()?
                            .SetFlyout(&flyout)?;
                    }
                    Handle::Generated(GeneratedHandle::SplitButton(control)) => {
                        control.value.SetFlyout(&flyout)?;
                    }
                    _ => return Err(WinUiError::InvalidObject(target)),
                }
                let closed = Rc::new(RefCell::new(NativeCallbackEvent::<Callback<()>>::default()));
                let closed_for_event = Rc::clone(&closed);
                let _closed = base.Closed(local::handler(move |_, _| {
                    if let Some(handler) = closed_for_event.borrow().handler(()) {
                        closed_queue.queue(
                            None,
                            Some(QueuedEvent {
                                object: target,
                                event: EventId::FlyoutClosed,
                                handler,
                            }),
                        );
                    }
                }))?;
                self.flyouts.insert(
                    target,
                    NativeFlyout {
                        value: flyout,
                        content,
                        placement,
                        constrain_to_root_bounds,
                        transient,
                        closed,
                        _closed,
                    },
                );
            }
            let record = self
                .flyouts
                .get_mut(&target)
                .ok_or(WinUiError::InvalidObject(target))?;
            if record.content != content {
                record.value.SetContent(None::<&native::UIElement>)?;
                self.flyout_owners.remove(&record.content);
            }
            record.value.SetContent(content_element.as_ref().unwrap())?;
            let base = record.value.cast::<native::IFlyoutBase>()?;
            base.SetPlacement(flyout_placement(placement))?;
            base.SetShouldConstrainToRootBounds(constrain_to_root_bounds)?;
            base.SetShowMode(flyout_show_mode(transient))?;
            record.closed.borrow_mut().set(on_closed);
            record.content = content;
            record.placement = placement;
            record.constrain_to_root_bounds = constrain_to_root_bounds;
            record.transient = transient;
            self.flyout_owners.insert(content, target);
        } else {
            if let Some(record) = self.flyouts.remove(&target) {
                record.value.SetContent(None::<&native::UIElement>)?;
                self.flyout_owners.remove(&record.content);
            }
            match handle {
                Handle::Generated(GeneratedHandle::Button(control)) => {
                    control.value.SetFlyout(None::<&native::FlyoutBase>)?;
                }
                Handle::Generated(GeneratedHandle::DropDownButton(control)) => {
                    control
                        .value
                        .cast::<native::IButton>()?
                        .SetFlyout(None::<&native::FlyoutBase>)?;
                }
                Handle::Generated(GeneratedHandle::SplitButton(control)) => {
                    control.value.SetFlyout(None::<&native::FlyoutBase>)?;
                }
                _ => return Err(WinUiError::InvalidObject(target)),
            }
        }
        Ok(())
    }

    /// Shows or hides a declared flyout on behalf of the application.
    pub(super) fn set_flyout_open(
        &mut self,
        target: ObjectId,
        open: bool,
    ) -> Result<(), WinUiError> {
        let record = self
            .flyouts
            .get(&target)
            .ok_or(WinUiError::MissingObject(target))?;
        let base = record.value.cast::<native::IFlyoutBase>()?;
        if open {
            // The target's own click may already have opened it.
            if !base.IsOpen()? {
                let element = self
                    .ui_element(target)?
                    .cast::<native::FrameworkElement>()?;
                base.ShowAt(&element)?;
            }
        } else {
            base.Hide()?;
        }
        Ok(())
    }

    pub(super) fn set_menu(
        &mut self,
        target: ObjectId,
        menu: Option<&Menu>,
        revision: u64,
    ) -> Result<(), WinUiError> {
        let kind = self.kind(target)?;
        if let Some(menu) = menu
            && let Some(current) = self.menus.get_mut(&target)
            && current.revision == revision
        {
            current.menu.clone_from(menu);
            return Ok(());
        }
        if let Some(previous) = self.menus.remove(&target) {
            if let Some(flyout) = &previous.flyout {
                flyout.cast::<native::IFlyoutBase>()?.Hide()?;
            }
            match kind {
                ObjectType::Button | ObjectType::DropDownButton => self
                    .ui_element(target)?
                    .cast::<native::IButton>()?
                    .SetFlyout(None::<&native::FlyoutBase>)?,
                ObjectType::MenuBarItem => {
                    let Some(Handle::Generated(GeneratedHandle::MenuBarItem(item))) =
                        self.handles.get(&target)
                    else {
                        return Err(WinUiError::InvalidObject(target));
                    };
                    let peer = native::FrameworkElementAutomationPeer::CreatePeerForElement(item)?;
                    let provider = peer
                        .GetPattern(native::PatternInterface::ExpandCollapse)?
                        .cast::<native::IExpandCollapseProvider>()?;
                    if provider.ExpandCollapseState()? == native::ExpandCollapseState::Expanded {
                        provider.Collapse()?;
                    }
                    // WinUI's MenuBarItem mirrors item removals, but ignores vector resets.
                    let items = item.Items()?;
                    while items.Size()? != 0 {
                        items.RemoveAtEnd()?;
                    }
                }
                // Clearing restores style-provided flyouts, such as TextBox editing commands.
                _ => self
                    .ui_element(target)?
                    .cast::<native::IDependencyObject>()?
                    .ClearValue(&native::UIElement::ContextFlyoutProperty()?)?,
            }
            drop(previous);
        }
        let Some(menu) = menu else {
            return Ok(());
        };
        let mut revokers = Vec::new();
        let flyout = if kind == ObjectType::MenuBarItem {
            let Some(Handle::Generated(GeneratedHandle::MenuBarItem(item))) =
                self.handles.get(&target)
            else {
                return Err(WinUiError::InvalidObject(target));
            };
            build_menu_items(
                &menu.items,
                &item.Items()?,
                &mut revokers,
                &self.event_queue,
                target,
                revision,
                menu.compact,
            )?;
            None
        } else {
            let flyout = native::MenuFlyout::new()?;
            build_menu_items(
                &menu.items,
                &flyout.Items()?,
                &mut revokers,
                &self.event_queue,
                target,
                revision,
                menu.compact,
            )?;
            let element = self.ui_element(target)?;
            if matches!(kind, ObjectType::Button | ObjectType::DropDownButton) {
                element.cast::<native::IButton>()?.SetFlyout(&flyout)?;
            } else {
                element.SetContextFlyout(&flyout)?;
            }
            Some(flyout)
        };
        self.menus.insert(
            target,
            NativeMenu {
                menu: menu.clone(),
                revision,
                flyout,
                _revokers: revokers,
            },
        );
        Ok(())
    }

    pub(super) fn set_command_bar_flyout(
        &mut self,
        target: ObjectId,
        flyout: Option<&CommandBarFlyout>,
        revision: u64,
    ) -> Result<(), WinUiError> {
        if self.kind(target)? != ObjectType::Button {
            return Err(WinUiError::InvalidObject(target));
        }
        if let Some(flyout) = flyout
            && let Some(current) = self.command_bar_flyouts.get_mut(&target)
            && current.revision == revision
        {
            current.flyout.clone_from(flyout);
            return Ok(());
        }
        if let Some(previous) = self.command_bar_flyouts.remove(&target) {
            previous.native.cast::<native::IFlyoutBase>()?.Hide()?;
            self.ui_element(target)?
                .cast::<native::IButton>()?
                .SetFlyout(None::<&native::FlyoutBase>)?;
            self.released_images
                .extend(previous.images.into_iter().map(ImageUse::release));
        }
        let Some(flyout) = flyout else {
            return Ok(());
        };
        let native = native::CommandBarFlyout::new()?;
        let primary = native.PrimaryCommands()?;
        let secondary = native.SecondaryCommands()?;
        let mut revokers = Vec::new();
        let mut images = Vec::new();
        for command in flyout.primary.iter() {
            primary.Append(&self.build_command_bar_element(
                command,
                &mut revokers,
                &mut images,
                target,
                revision,
            )?)?;
        }
        for command in flyout.secondary.iter() {
            secondary.Append(&self.build_command_bar_element(
                command,
                &mut revokers,
                &mut images,
                target,
                revision,
            )?)?;
        }
        self.ui_element(target)?
            .cast::<native::IButton>()?
            .SetFlyout(&native)?;
        self.command_bar_flyouts.insert(
            target,
            NativeCommandBarFlyout {
                flyout: flyout.clone(),
                revision,
                native,
                _revokers: revokers,
                images,
            },
        );
        Ok(())
    }

    fn build_command_bar_element(
        &mut self,
        command: &CommandBarCommand,
        revokers: &mut Vec<windows_core::EventRevoker>,
        images: &mut Vec<ImageUse>,
        target: ObjectId,
        revision: u64,
    ) -> Result<native::ICommandBarElement, WinUiError> {
        match command {
            CommandBarCommand::Button {
                key,
                label,
                icon,
                enabled,
            } => {
                let button = native::AppBarButton::new()?;
                button.SetLabel(label)?;
                button.cast::<native::IControl>()?.SetIsEnabled(*enabled)?;
                if let Some(icon) = icon {
                    let image = self.shared_icon_image(icon)?;
                    button.SetIcon(&icon_element(icon, image.as_deref())?)?;
                    images.extend(image);
                }
                let clicked_key = key.clone();
                let clicked_queue = Rc::clone(&self.event_queue);
                revokers.push(button.cast::<native::IButtonBase>()?.Click(local::handler(
                    move |_, _| {
                        clicked_queue.queue(
                            None,
                            Some(QueuedEvent {
                                object: target,
                                event: EventId::CommandInvoked,
                                handler: QueuedHandler::Presentation {
                                    revision,
                                    key: clicked_key.clone(),
                                },
                            }),
                        );
                    },
                ))?);
                Ok(button.cast()?)
            }
            CommandBarCommand::Separator { .. } => Ok(native::AppBarSeparator::new()?.cast()?),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_menu_items(
    items: &[MenuItem],
    output: &IVector<native::MenuFlyoutItemBase>,
    revokers: &mut Vec<windows_core::EventRevoker>,
    event_queue: &Rc<NativeEventQueue>,
    target: ObjectId,
    revision: u64,
    compact: bool,
) -> Result<(), WinUiError> {
    for entry in items {
        let item: native::MenuFlyoutItemBase = match entry {
            MenuItem::Item {
                key,
                label,
                enabled,
            } => {
                let item = native::MenuFlyoutItem::new()?;
                item.SetText(label)?;
                item.cast::<native::IControl>()?.SetIsEnabled(*enabled)?;
                if compact {
                    let element = item.cast::<native::IDependencyObject>()?;
                    let height: IInspectable =
                        windows_reference::IReference::from(22.0_f64).into();
                    element.SetValue(&native::FrameworkElement::MinHeightProperty()?, &height)?;
                    let padding: IInspectable = windows_reference::IReference::from(
                        native::Thickness {
                            left: 10.0,
                            top: 0.0,
                            right: 10.0,
                            bottom: 0.0,
                        },
                    )
                    .into();
                    element.SetValue(&native::Control::PaddingProperty()?, &padding)?;
                }
                let clicked_key = key.clone();
                let clicked_queue = Rc::clone(event_queue);
                revokers.push(item.Click(local::handler(move |_, _| {
                    clicked_queue.queue(
                        None,
                        Some(QueuedEvent {
                            object: target,
                            event: EventId::MenuItemInvoked,
                            handler: QueuedHandler::Presentation {
                                revision,
                                key: clicked_key.clone(),
                            },
                        }),
                    );
                }))?);
                item.cast()?
            }
            MenuItem::Separator { .. } => native::MenuFlyoutSeparator::new()?.cast()?,
            MenuItem::Submenu { label, items, .. } => {
                let item = native::MenuFlyoutSubItem::new()?;
                item.SetText(label)?;
                build_menu_items(
                    items,
                    &item.Items()?,
                    revokers,
                    event_queue,
                    target,
                    revision,
                    compact,
                )?;
                item.cast()?
            }
        };
        output.Append(&item)?;
    }
    Ok(())
}
