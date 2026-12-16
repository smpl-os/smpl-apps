"""Headless source and release contracts for the native smplOS bar."""

import pathlib
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
BAR = ROOT / "smpl-bar"


class SmplBarContracts(unittest.TestCase):
    def test_native_shell_uses_shared_alpha_backend_and_native_panel_primitives(self):
        source = (BAR / "src/main.rs").read_text()
        panel = (BAR / "src/panel.rs").read_text()
        self.assertIn("smpl_common::init(app_id", source)
        self.assertIn("ThemeRole::Application", source)
        self.assertIn("ThemeRole::Popup", source)
        self.assertIn("slint::set_xdg_app_id(app_id)", source)
        self.assertIn("LayerShell::bind", panel)
        self.assertIn("set_exclusive_zone", panel)
        self.assertIn("_NET_WM_STRUT_PARTIAL", panel)
        self.assertNotIn("std::process::Command::new", source)

    def test_ui_covers_side_by_side_bar_tray_and_native_popups(self):
        ui = (BAR / "ui/main.slint").read_text()
        for component in (
            "BarWindow",
            "QuickSettingsWindow",
            "UsbWindow",
            "WorkspaceOverviewWindow",
            "KeypadCheatsheetWindow",
            "IdentifyWindow",
            "TrayMenuWindow",
        ):
            self.assertIn(f"component {component}", ui)
        self.assertIn("workspace-overview", ui)
        self.assertIn("click-through", ui)
        self.assertIn("sni-items", ui)
        self.assertIn("overlay-image", ui)

    def test_telemetry_is_opt_in_and_measurement_is_private(self):
        telemetry = (ROOT / "smpl-shell/src/telemetry.rs").read_text()
        benchmark = (BAR / "scripts/benchmark.py").read_text()
        self.assertIn("SMPL_BAR_TELEMETRY", telemetry)
        self.assertIn("return Self { inner: None }", telemetry)
        self.assertIn("--backend=headless-backend.so", benchmark)
        self.assertIn("--renderer=pixman", benchmark)
        self.assertNotIn("/tmp", benchmark)
        self.assertNotIn("xvfb-run", benchmark)

    def test_sni_host_has_watcher_icons_menu_activation_and_owner_recovery(self):
        config = (ROOT / "smpl-shell/src/config.rs").read_text()
        sni = (BAR / "src/sni.rs").read_text()
        self.assertNotIn("generic StatusNotifierItem support is not implemented", config)
        self.assertIn("org.kde.StatusNotifierWatcher", sni)
        self.assertIn("StatusNotifierItemRegistered", sni)
        self.assertIn("IconPixmap", sni)
        self.assertIn("AttentionIconPixmap", sni)
        self.assertIn("com.canonical.dbusmenu", sni)
        self.assertIn("NameOwnerChanged", sni)
        self.assertIn('"Activate"', sni)

    def test_fixed_32px_layout_keyboard_title_and_tray_theme_contracts(self):
        ui = (BAR / "ui/main.slint").read_text()
        source = (BAR / "src/main.rs").read_text()
        compositor = (ROOT / "smpl-shell/src/compositor.rs").read_text()
        self.assertIn("const BAR_CROSS_AXIS_SIZE: usize = 32;", source)
        self.assertIn("height: 28px;", ui)
        self.assertIn("padding-top: 2px;", ui)
        self.assertIn("padding-bottom: 2px;", ui)
        self.assertIn("alignment: center;", ui)
        self.assertIn("winit.set_resizable(false);", source)
        self.assertIn("winit.set_min_inner_size(Some(size));", source)
        self.assertIn("winit.set_max_inner_size(Some(size));", source)
        self.assertIn('tip: "Workspace overview on " + root.monitor-label', ui)
        self.assertNotIn("icon: root.monitor-label", ui)
        self.assertIn("if item.has-icon && item.themed-icon: Image", ui)
        self.assertIn("if item.has-icon && !item.themed-icon: Image", ui)
        self.assertIn("colorize: item.attention ? Theme.warning : Theme.fg", ui)
        apply_system = source[source.index("fn apply_system"):source.index("fn apply_provider_state")]
        self.assertNotIn("set_keyboard_visible", apply_system)
        self.assertIn("state.keyboard.visible", source)
        self.assertIn("is_shell_surface", compositor)
        self.assertIn('"GitHub Copilot"', source)
        self.assertIn('"unrecolored_icons"', source)

    def test_popup_callbacks_route_through_os_mutual_exclusion(self):
        source = (BAR / "src/main.rs").read_text()
        callbacks = source[source.index("fn bind_bar_callbacks"):source.index("fn handle_request")]
        self.assertIn('["popup-toggle", target.argument()]', callbacks)
        for target in (
            "quick-settings",
            "usb-popup",
            "workspace-overview",
            "calendar-popup",
            "notification-hub",
        ):
            self.assertIn(f'"{target}"', callbacks)
        self.assertIn("signal_start_menu(libc::SIGUSR1)", callbacks)
        self.assertNotIn('spawn_after_global_close(["toggle-start-menu"])', callbacks)
        self.assertNotIn('["toggle-calendar"]', callbacks)
        self.assertNotIn('["toggle-notif-center"]', callbacks)

    def test_preview_has_distinct_identity_and_panel_config_contracts(self):
        source = (BAR / "src/main.rs").read_text()
        config = (ROOT / "smpl-shell/src/config.rs").read_text()
        compositor = (ROOT / "smpl-shell/src/compositor.rs").read_text()
        self.assertIn('PREVIEW_APP_ID: &str = "smpl-bar-preview"', source)
        self.assertIn("preview requires Hyprland", source)
        self.assertIn("preview_offset_y", source)
        self.assertIn("PanelEdge", config)
        self.assertIn("PanelMode", config)
        self.assertIn("bar_edge", config)
        self.assertIn("EventStream", compositor)
        self.assertNotIn('["msg", "event-stream"]', compositor)
        self.assertIn("PlacePopup", compositor)

    def test_settings_preferences_win_without_replacing_native_layout(self):
        config = (ROOT / "smpl-shell/src/config.rs").read_text()
        settings = (ROOT / "settings/src/taskbar.rs").read_text()
        settings_ui = (ROOT / "settings/ui/main.slint").read_text()
        panel = (BAR / "src/panel.rs").read_text()
        ui = (BAR / "ui/main.slint").read_text()

        self.assertLess(
            config.index("if paths.native.exists()"),
            config.index("if paths.legacy.exists()"),
        )
        self.assertIn('"bar_edge"', settings)
        self.assertIn('"bar_mode"', settings)
        self.assertNotIn("bar_height", settings)
        self.assertNotIn("bar-height", settings)
        self.assertIn('rename = "height", skip_serializing', config)
        self.assertIn('runtime.run("bar-ctl", &["apply"])?', settings)
        self.assertNotIn('runtime.run(\n            "eww"', settings)
        for edge in ("Bottom", "Top", "Left", "Right"):
            self.assertIn(f'"{edge}"', settings_ui)
        self.assertIn('"Pinned", "Floating"', settings_ui)
        self.assertIn('for edge[idx] in ["Bottom", "Top", "Left", "Right"]', settings_ui)
        self.assertIn('for mode[idx] in ["Pinned", "Floating"]', settings_ui)
        for edge in ("Left", "Right"):
            self.assertIn(f"PanelEdge::{edge}", panel)
        self.assertIn("Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM", panel)
        self.assertIn("Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM", panel)
        self.assertIn("if root.vertical: VerticalLayout", ui)

    def test_click_through_is_real_on_x11_and_rejected_on_wayland(self):
        source = (BAR / "src/main.rs").read_text()
        panel = (BAR / "src/panel.rs").read_text()
        self.assertIn("keypad click-through rejected", source)
        self.assertIn("set_input_passthrough", panel)
        self.assertIn("shape_rectangles", panel)
        self.assertIn('ProviderAction::ToggleCheatsheet', source)
        self.assertIn("CheatsheetVisibilityChanged", (BAR / "src/providers.rs").read_text())

    def test_quick_settings_responsive_layout_actions_and_brand_contracts(self):
        ui = (BAR / "ui/main.slint").read_text()
        source = (BAR / "src/main.rs").read_text()
        quick = ui[ui.index("component QuickSettingsWindow") : ui.index(
            "component UsbWindow"
        )]
        for property_name in (
            "layout-columns",
            "layout-overflows-width",
            "layout-scrolls",
            "layout-content-width",
            "layout-viewport-width",
        ):
            self.assertIn(f"out property <", quick)
            self.assertIn(property_name, quick)
        self.assertIn("viewport-height: max(self.height, quick-content.min-height)", quick)
        self.assertIn("height: self.min-height;", quick)
        self.assertIn("quick-scroll-indicator := Rectangle", quick)
        self.assertIn("visible: root.layout-scrolls;", quick)
        for action in (
            'root.toggle("wifi")',
            'root.toggle("bluetooth")',
            'root.toggle("wired")',
            'root.toggle("airplane")',
            'root.toggle("nightlight")',
            'root.toggle("dnd")',
            'root.toggle("dictation")',
            'root.toggle("volume")',
            'root.open-tool("network")',
            'root.open-tool("settings")',
            'root.action("logout-request")',
            'root.action("logout-cancel")',
            'root.action("logout-confirmed")',
            'root.action("poweroff")',
            "root.set-volume(value)",
            "root.set-brightness(value)",
        ):
            self.assertIn(action, quick)
        for implementation in (
            '["brightness-ctl", value, "set"]',
            '["volume-ctl", "set", value]',
            '["volume-ctl", "toggle"]',
            '["nm-connection-editor"]',
            '"smplos-settings"',
            '"smplos-session-logout", "--confirmed"',
            '"systemctl", "poweroff"',
        ):
            self.assertIn(implementation, source)
        self.assertNotIn('"loginctl"', source)
        self.assertNotIn('"terminate-user"', source)
        self.assertIn("logout-confirmation", quick)
        self.assertIn("action-error", quick)
        self.assertIn('@image-url("assets/start.svg")', ui)
        self.assertNotIn('icon: "󰍜"', ui)
        self.assertNotIn("drop-shadow", quick)
        self.assertNotIn("blur", quick.lower())
        slider = ui[
            ui.index("component QuickSlider") : ui.index("component CommandAction")
        ]
        self.assertIn("height: 42px;", slider)
        self.assertIn("width: 100%;", slider)
        self.assertIn("horizontal-stretch: 1;", slider)
        self.assertIn("alignment: center;", slider)
        self.assertIn("min-width: 72px;", slider)
        self.assertIn("track := Rectangle {", slider)
        self.assertIn("height: 100%;", slider)
        self.assertIn("x: 6px;", slider)
        self.assertIn(
            "width: max(0px, parent.width - 12px) * clamp(root.value, root.minimum, 100) / 100;",
            slider,
        )
        self.assertIn(
            "x: (parent.width - 12px) * clamp(root.value, root.minimum, 100) / 100;",
            slider,
        )
        self.assertIn("width: 12px;", slider)
        self.assertNotIn("max(6px", slider)
        self.assertIn("root.dragging = true;", slider)
        self.assertIn("moved =>", slider)
        self.assertIn("if (self.pressed)", slider)
        self.assertIn("event.kind == PointerEventKind.up && root.dragging", slider)
        self.assertIn("scroll-event(event) =>", slider)
        self.assertIn("if (event.delta-y != 0px)", slider)
        self.assertIn("event.delta-y < 0px ? 5 : -5", slider)
        self.assertIn("root.change(root.value);", slider)
        self.assertLess(
            slider.index("root.dragging = true;"),
            slider.index("event.kind == PointerEventKind.up && root.dragging"),
        )
        self.assertEqual(slider.count("root.change(root.value);"), 4)
        self.assertIn("min-height: 1px;", quick)
        self.assertIn("dragging <=> root.volume-dragging;", quick)
        self.assertIn("dragging <=> root.brightness-dragging;", quick)
        self.assertIn("volume-slider := QuickSlider", quick)
        self.assertIn("layout-volume-track-width", quick)
        brightness_start = source.index("ui.on_set_brightness")
        brightness_callback = source[
            brightness_start : source.index(
                "let telemetry = telemetry.clone();", brightness_start
            )
        ]
        self.assertIn("brightness_write.schedule(", brightness_callback)
        self.assertIn("sampler.remember_brightness(", brightness_callback)
        self.assertIn("ui.set_brightness(brightness.into())", brightness_callback)
        self.assertNotIn("spawn_quick_command(", brightness_callback)
        self.assertIn("if !ui.get_volume_dragging()", source)
        self.assertIn("if !ui.get_brightness_dragging()", source)
        self.assertIn("430.0,\n            500.0,", source)
        start_icon = (BAR / "ui/assets/start.svg").read_text()
        self.assertIn('M 221 95', start_icon)
        self.assertIn('H 109', start_icon)

        rust = (BAR / "src/main.rs").read_text()
        self.assertIn("WindowEvent::PointerPressed", rust)
        self.assertIn("WindowEvent::PointerMoved", rust)
        self.assertIn("WindowEvent::PointerReleased", rust)
        self.assertIn("WindowEvent::PointerScrolled", rust)
        self.assertIn("pointer release did not invoke the volume callback", rust)
        self.assertIn("wheel event did not invoke the volume callback", rust)

    def test_quick_settings_two_column_geometry_fits_without_scrolling(self):
        ui = (BAR / "ui/main.slint").read_text()
        quick = ui[ui.index("component QuickSettingsWindow") : ui.index(
            "component UsbWindow"
        )]
        card = ui[
            ui.index("component QuickSettingCard") : ui.index("component QuickSlider")
        ]
        action = ui[
            ui.index("component CommandAction") : ui.index("component BarWindow")
        ]
        self.assertIn("alignment: center;", action)
        self.assertIn("height: 66px;", card)
        self.assertEqual(quick.count("QuickSettingCard {"), 8)
        self.assertIn("root.width >= 340px ? 2 : 1", quick)
        self.assertNotIn("PopupHeader", quick)
        self.assertNotIn("SMPL / COMMAND CENTER", quick)
        self.assertNotIn("Quick Settings", quick)
        self.assertIn("preferred-height: 500px;", quick)

        popup_height = 500
        viewport_height = popup_height - 2 - 24 - 40 - 8
        content_height = 4 + 20 + (2 * 42) + 32 + (4 * 66) + (3 * 7)
        self.assertLessEqual(content_height, viewport_height)

    def test_quick_settings_icons_are_boxed_centered_and_brightness_is_serial(self):
        ui = (BAR / "ui/main.slint").read_text()
        source = (BAR / "src/main.rs").read_text()
        system = (BAR / "src/system.rs").read_text()
        card = ui[ui.index("component QuickSettingCard") : ui.index(
            "component QuickSlider"
        )]
        slider = ui[ui.index("component QuickSlider") : ui.index(
            "component CommandAction"
        )]
        action = ui[ui.index("component CommandAction") : ui.index(
            "export component BarWindow"
        )]

        for component, size in ((card, "34px"), (slider, "30px"), (action, "26px")):
            self.assertIn(f"width: {size};", component)
            self.assertIn(f"height: {size};", component)
            self.assertIn("x: 0px;", component)
            self.assertIn("y: 0px;", component)
            self.assertIn("width: 100%;", component)
            self.assertIn("height: 100%;", component)
            self.assertIn("horizontal-alignment: center;", component)
            self.assertIn("vertical-alignment: center;", component)
            self.assertIn("alignment: center;", component)

        self.assertIn("BRIGHTNESS_DEBOUNCE", source)
        self.assertIn("brightness_command.is_some()", source)
        self.assertIn("brightness_write.take_ready", source)
        self.assertIn("brightness_write.retain_ui", source)
        self.assertIn("retain_brightness", source)
        self.assertNotIn("spawn_quick_command(\n", source[source.index(
            "ui.on_set_brightness"
        ):source.index("let telemetry = telemetry.clone();", source.index(
            "ui.on_set_brightness"
        ))])
        self.assertIn("state.brightness = self.last_brightness", system)
        self.assertIn("remember_brightness", system)

        self.assertIn("GridLayout {", slider)
        self.assertIn("width: 30px;", slider)
        self.assertIn("width: 64px;", slider)
        self.assertIn("width: 38px;", slider)
        self.assertIn("label-text := Text", slider)
        self.assertIn("value-text := Text", slider)
        self.assertEqual(slider.count("vertical-alignment: center;") >= 3, True)

    def test_all_native_popups_are_floating_bounded_and_explicitly_dismissed(self):
        source = (BAR / "src/main.rs").read_text()
        compositor = (ROOT / "smpl-shell/src/compositor.rs").read_text()
        for title in (
            "smpl-bar:quick-settings",
            "smpl-bar:usb",
            "smpl-bar:workspace-overview",
            "smpl-bar:keypad-cheatsheet",
            "smpl-bar:tray-menu",
        ):
            self.assertIn(f'"{title}"', source)
        self.assertGreaterEqual(source.count("show_popup_at_anchor("), 6)
        self.assertIn("Request::ClosePopups", source)
        self.assertNotIn("observe_popup_focus", source)
        self.assertNotIn("focus-left-popup", source)
        self.assertIn("Action::PlacePopup", source)
        self.assertIn("resizewindowpixel exact", compositor)
        self.assertIn("set_floating", compositor)
        self.assertIn("active_window_is_popup", (ROOT / "smpl-shell/src/monitor.rs").read_text())

    def test_window_switcher_uses_shared_backend_model_and_resident_ipc(self):
        ui = (BAR / "ui/main.slint").read_text()
        source = (BAR / "src/main.rs").read_text()
        compositor = (ROOT / "smpl-shell/src/compositor.rs").read_text()
        monitor = (ROOT / "smpl-shell/src/monitor.rs").read_text()
        ipc = (ROOT / "smpl-shell/src/ipc.rs").read_text()

        self.assertIn("component WindowSwitcherWindow", ui)
        self.assertIn('title: "smpl-bar:window-switcher"', ui)
        self.assertIn("event.text == Key.Escape", ui)
        self.assertIn("event.text == Key.Return", ui)
        self.assertIn("pub struct Window", monitor)
        self.assertIn("pub enum WindowHandle", monitor)
        self.assertIn("pub windows: Vec<Window>", monitor)
        self.assertIn("Action::FocusWindow", compositor)
        self.assertIn("FocusWindow", compositor)
        self.assertIn("_NET_ACTIVE_WINDOW", compositor)
        self.assertIn("popup window-switcher", (BAR / "README.md").read_text())
        self.assertIn('"window-switcher"', source)
        self.assertIn("PopupDirection", ipc)
        self.assertIn("Commit", ipc)
        self.assertIn("window-switcher [next|prev|commit]", (BAR / "README.md").read_text())
        self.assertIn("commit_window_switcher(", source)
        switcher = ui[ui.index("component WindowSwitcherWindow"):ui.index("component UsbWindow")]
        self.assertIn("key-released(event)", switcher)
        self.assertIn("event.text == Key.Alt", switcher)
        self.assertIn("WindowEvent::KeyReleased", source)
        self.assertIn("if !popups.borrow().has_visible_popup()", source)
        self.assertIn("fn has_visible_popup(&self)", source)
        self.assertIn("window_mru", compositor)
        self.assertIn("promote_window", compositor)
        self.assertNotIn("hyprctl", source)

    def test_window_switcher_commits_when_alt_released_before_focus(self):
        source = (BAR / "src/main.rs").read_text()
        watcher = source[source.index("fn watch_window_switcher_alt("):source.index(
            "fn initial_window_switcher_index("
        )]
        self.assertIn("watch_window_switcher_alt(popups, compositor);", source)
        self.assertIn("on_winit_window_event", watcher)
        self.assertIn("WinitEvent::ModifiersChanged", watcher)
        self.assertIn("!modifiers.state().alt_key()", watcher)
        self.assertIn("focused.get()", watcher)
        self.assertIn("Duration::ZERO", watcher)
        # A chooser that never gains focus cannot see Alt release and must not stick.
        self.assertIn("Duration::from_millis(750)", watcher)
        self.assertIn("close_all()", watcher)
        self.assertIn("std::ptr::eq(popup.ui.window(), target)", watcher)

    def test_quick_settings_escape_closes_popup_but_not_persistent_panel(self):
        ui = (BAR / "ui/main.slint").read_text()
        source = (BAR / "src/main.rs").read_text()
        bar = ui[ui.index("component BarWindow") : ui.index(
            "component QuickSettingsWindow"
        )]
        quick = ui[ui.index("component QuickSettingsWindow") : ui.index(
            "component UsbWindow"
        )]
        self.assertIn("forward-focus: quick-scope;", quick)
        self.assertIn("quick-scope := FocusScope", quick)
        self.assertIn("event.text == Key.Escape", quick)
        self.assertIn("root.close();", quick)
        self.assertNotIn("Key.Escape", bar)
        self.assertIn("window.focus_window()", source)

    def test_taskbar_workspace_position_and_clock_apply_contract(self):
        ui = (BAR / "ui/main.slint").read_text()
        source = (BAR / "src/main.rs").read_text()
        bar = ui[ui.index("component BarWindow") : ui.index(
            "component QuickSettingsWindow"
        )]
        horizontal = bar[bar.index("if !root.vertical: HorizontalLayout") : bar.index(
            "if root.vertical: VerticalLayout"
        )]
        self.assertEqual(horizontal.count("if show-workspaces &&"), 2)
        self.assertEqual(horizontal.count("horizontal-stretch: 0;"), 2)
        self.assertIn("if show-title && !workspace-center: Text", horizontal)
        self.assertLess(
            horizontal.index("if root.workspace-center: Rectangle"),
            horizontal.index("if show-workspaces && workspace-center: HorizontalLayout"),
        )
        self.assertIn("update_clock(bar, config);", source[source.index(
            "fn apply_config"
        ):source.index("fn apply_system")])

    def test_hyprland_popup_focuses_exact_window_after_placement_only(self):
        compositor = (ROOT / "smpl-shell/src/compositor.rs").read_text()
        popup = compositor[
            compositor.index("    fn place_window("):
            compositor.index("    fn place_matching_window(", compositor.index(
                "    fn place_window("
            ))
        ]
        placement = compositor[
            compositor.index("    fn place_matching_window(", compositor.index(
                "    fn place_window("
            )):
            compositor.index("\n}\n\nfn event_needs_snapshot")
        ]
        self.assertIn("WindowPlacement {", popup)
        self.assertIn("focus_after_placement: true", popup)
        self.assertLess(placement.index("movewindowpixel"), placement.index(
            "hl.dsp.focus({{window=hl.get_window('address:{}')}})"
        ))
        self.assertIn("if placement.focus_after_placement", placement)
        panel = compositor[
            compositor.index("    fn place_panel("):
            compositor.index("    fn place_window(")
        ]
        self.assertIn("WindowPlacement {", panel)
        self.assertIn("focus_after_placement: false", panel)


if __name__ == "__main__":
    unittest.main()
