#!/usr/bin/env python3
"""Positive and adversarial integration-source cases for Files font ownership."""
from pathlib import Path
from itertools import combinations
import re
import unittest
from production_wiring import (verify_files_font_group_wiring,
                               verify_workspace_font_group_wiring,
                               verify_overlay_font_zoom_order)

ROOT = Path(__file__).resolve().parent.parent
MAIN = (ROOT / 'src/main.rs').read_text()
WORKSPACE = (ROOT / 'src/reference_workspace.rs').read_text()
REGISTRATION = '''self.font_zoom.register(
            panel_rect,
            panel_response.response.layer_id,
            font_zoom::FontGroup::Ui,
        );'''


class FilesFontWiring(unittest.TestCase):
    def rejected(self, main=MAIN, workspace=WORKSPACE):
        self.assertTrue(main != MAIN or workspace != WORKSPACE, 'Mutation must change production source')
        with self.assertRaises(AssertionError):
            verify_files_font_group_wiring(main, workspace)

    def test_actual_production_dock_and_drawer(self):
        actual = verify_files_font_group_wiring(MAIN, WORKSPACE)
        self.assertEqual(actual['layer'], 'owner response')
        self.assertEqual(actual['font_group'], 'Ui')

    def test_whitespace_and_identifier_changes_keep_same_semantics(self):
        source = MAIN.replace('panel_response', 'surface_reply').replace('panel_rect', 'surface_bounds')
        self.assertEqual(verify_files_font_group_wiring(source, WORKSPACE)['owner_response'], 'surface_reply')

    def test_parent_layer_does_not_satisfy_guard(self):
        self.rejected(MAIN.replace('panel_response.response.layer_id,\n            font_zoom::FontGroup::Ui', 'root_ui.layer_id(),\n            font_zoom::FontGroup::Ui'))

    def test_wrong_font_group_rejected(self):
        self.rejected(MAIN.replace(REGISTRATION, REGISTRATION.replace('FontGroup::Ui', 'FontGroup::Main')))

    def test_unrelated_rectangle_rejected(self):
        self.rejected(MAIN.replace('let panel_rect = panel_response.response.rect;', 'let panel_rect = root_ui.max_rect();'))

    def test_different_drawer_renderer_rejected(self):
        self.rejected(MAIN.replace('frame,\n                &mut render_body,', 'frame,\n                &mut other_body,'))

    def test_nested_drawer_id_cannot_hide_a_different_renderer(self):
        self.rejected(MAIN.replace('"reference-navigation-drawer"', '{ other_body(); "reference-navigation-drawer" }', 1))

    def test_nested_dead_owner_cannot_satisfy_guard(self):
        source = MAIN.replace('let panel_response = if let Some(rect) = drawer {', 'if false { let panel_response = if let Some(rect) = drawer {', 1)
        source = source.replace('// File-browser shortcuts require', '} // File-browser shortcuts require', 1)
        self.rejected(source)

    def test_comment_registration_is_not_executable_wiring(self):
        self.rejected(MAIN.replace(REGISTRATION, '/* ' + REGISTRATION + ' */'))

    def test_string_registration_is_not_executable_wiring(self):
        self.rejected(MAIN.replace(REGISTRATION, 'let example = r#"' + REGISTRATION + '"#;'))

    def test_dead_block_registration_is_not_top_level_wiring(self):
        self.rejected(MAIN.replace(REGISTRATION, 'if false { ' + REGISTRATION + ' }'))

    def test_duplicate_registration_rejected(self):
        self.rejected(MAIN.replace(REGISTRATION, REGISTRATION + '\n' + REGISTRATION))

    def test_wrong_drawer_order_rejected(self):
        self.rejected(workspace=WORKSPACE.replace('.order(egui::Order::Middle)', '.order(egui::Order::Background)'))

    def test_missing_drawer_owner_rejected(self):
        self.rejected(MAIN.replace('reference_workspace::show_inspector_drawer(', 'reference_workspace::other_helper('))


class WorkspaceFontWiring(unittest.TestCase):
    def rejected(self, source):
        self.assertNotEqual(source, MAIN, 'Mutation must change production source')
        with self.assertRaises(AssertionError):
            verify_workspace_font_group_wiring(source)

    def test_actual_four_mode_workspace(self):
        actual = verify_workspace_font_group_wiring(MAIN)
        self.assertEqual(actual['routes'], ('codex_ide', 'api', 'task', 'terminal'))
        self.assertEqual(actual['font_group'], 'Main')
        self.assertTrue(actual['exclusive'])

    def test_comments_and_whitespace_keep_same_semantics(self):
        source = MAIN.replace('self.render_reference_rich_canvas(ui);',
                              '/* canvas */ self . render_reference_rich_canvas ( ui ) ;')
        self.assertTrue(verify_workspace_font_group_wiring(source)['exclusive'])

    def test_ui_font_cannot_replace_main_font(self):
        self.rejected(MAIN.replace('theme::configure_workspace_text(ui.style_mut(), self.config.font_size);',
                                   'theme::configure_workspace_text(ui.style_mut(), self.config.effective_ui_font_size());'))

    def test_unclipped_content_rejected(self):
        self.rejected(MAIN.replace('ui.set_clip_rect(content.intersect(ui.clip_rect()));',
                                   'ui.set_clip_rect(ui.clip_rect());'))

    def test_codex_ide_keeps_its_unix_guard_and_clipped_surface(self):
        call = 'if let Some((owner, target, root)) = self.codex_ide_panel.show(ui)'
        self.rejected(MAIN.replace('#[cfg(unix)]\n                        ' + call, call))
        self.rejected(MAIN.replace(call, call.replace('show(ui)', 'show(root_ui)')))

    def test_codex_preview_preserves_project_and_owner(self):
        call = '.open_project_reference(owner, &target, &root)'
        self.rejected(MAIN.replace(call, '.open_project_reference(owner, &target, &self.root)'))
        self.rejected(MAIN.replace(call, '.open_reference(owner, &target, &root, None)'))

    def test_codex_ide_and_chat_cannot_render_together(self):
        self.rejected(MAIN.replace('} else if self.ai_chat_panel.is_open {',
                                   '} if self.ai_chat_panel.is_open {'))

    def test_wrong_api_surface_rejected(self):
        self.rejected(MAIN.replace('self.ai_chat_panel.show_in_workspace(ui, &self.config);',
                                   'self.ai_chat_panel.show_floating(ui, &self.config);'))

    def test_missing_task_render_rejected(self):
        self.rejected(MAIN.replace('.show(ui, |ui| self.render_sidebar_tasks(ui));',
                                   '.show(ui, |ui| {});'))

    def test_terminal_cannot_render_into_api_view(self):
        self.rejected(MAIN.replace('self.ai_chat_panel.show_in_workspace(ui, &self.config);',
                                   'self.ai_chat_panel.show_in_workspace(ui, &self.config); self.render_reference_rich_canvas(ui);'))

    def test_canvas_in_comment_cannot_satisfy_guard(self):
        self.rejected(MAIN.replace('self.render_reference_rich_canvas(ui);',
                                   '/* self.render_reference_rich_canvas(ui); */'))

    def test_trailing_comma_does_not_change_the_three_required_inputs(self):
        pattern = (r'(frame_pointer_input_blocked,\s*frame_selection_input_blocked,'
                   r'\s*frame_companion_input_blocked),(\s*\);)')
        source, count = re.subn(pattern, r'\1\2', MAIN)
        self.assertEqual(count, 1)
        self.assertTrue(verify_workspace_font_group_wiring(source)['exclusive'])

    def test_terminal_input_gates_cannot_be_disabled_removed_or_swapped(self):
        gates = ['frame_pointer_input_blocked', 'frame_selection_input_blocked',
                 'frame_companion_input_blocked']
        pattern = (r'self\.render_terminal_content\(\s*ui,\s*ctx,\s*'
                   + r',\s*'.join(gates) + r',?\s*\);')
        self.assertEqual(len(re.findall(pattern, MAIN)), 1)

        def reject_args(args):
            with self.subTest(args=args):
                call = f"self.render_terminal_content(ui, ctx, {', '.join(args)},);"
                self.rejected(re.sub(pattern, call, MAIN))

        for index in range(len(gates)):
            reject_args(gates[:index] + ['false'] + gates[index + 1:])
            reject_args(gates[:index] + gates[index + 1:])
        for left, right in combinations(range(len(gates)), 2):
            swapped = gates.copy()
            swapped[left], swapped[right] = gates[right], gates[left]
            reject_args(swapped)

    def test_content_must_be_registered_after_render(self):
        self.rejected(MAIN.replace('.register_workspace(workspace_rect, main_panel.inner, root_ui.layer_id());',
                                   '.register_workspace(workspace_rect, workspace_rect, root_ui.layer_id());'))


class OverlayFontZoomOrder(unittest.TestCase):
    def rejected(self, source):
        self.assertNotEqual(source, MAIN, 'Mutation must change production source')
        with self.assertRaises(AssertionError):
            verify_overlay_font_zoom_order(source)

    def test_actual_overlay_order_includes_all_dialogs(self):
        self.assertEqual(verify_overlay_font_zoom_order(MAIN),
                         ('render_floating_panels', 'notebook_panel.show', 'render_vim9_dialog',
                          'render_workspace_cli_delete_confirmation',
                          'render_terminal_close_confirmation', 'handle_font_zoom', 'sync_window_title'))

    def test_comments_and_whitespace_are_not_layout_dependencies(self):
        source = MAIN.replace('self.render_terminal_close_confirmation(ctx);',
                              '/* dialog */ self . render_terminal_close_confirmation ( ctx ) ;')
        self.assertEqual(verify_overlay_font_zoom_order(source)[-2:], ('handle_font_zoom', 'sync_window_title'))

    def test_missing_or_duplicate_overlay_or_zoom_rejected(self):
        for method in verify_overlay_font_zoom_order(MAIN):
            call = f'self.{method}(ctx);'
            with self.subTest(method=method):
                self.rejected(MAIN.replace(call, '', 1))
                self.rejected(MAIN.replace(call, call + call, 1))

    def test_zoom_before_terminal_confirmation_rejected(self):
        confirm = 'self.render_terminal_close_confirmation(ctx);'
        zoom = 'self.handle_font_zoom(ctx);'
        self.rejected(MAIN.replace(confirm, '', 1).replace(zoom, zoom + confirm, 1))

    def test_comment_string_and_dead_block_cannot_supply_confirmation(self):
        call = 'self.render_terminal_close_confirmation(ctx);'
        for replacement in ['/* ' + call + ' */', 'let example = r#"' + call + '"#;',
                            'if false { ' + call + ' }']:
            with self.subTest(replacement=replacement):
                self.rejected(MAIN.replace(call, replacement, 1))

    def test_cli_delete_confirmation_cannot_move_after_zoom(self):
        call = 'self.render_workspace_cli_delete_confirmation(ctx);'
        self.rejected(MAIN.replace(call, '', 1).replace(
            'self.handle_font_zoom(ctx);', 'self.handle_font_zoom(ctx); ' + call, 1))

    def test_no_later_overlay_after_zoom(self):
        self.rejected(MAIN.replace('self.handle_font_zoom(ctx);',
                                   'self.handle_font_zoom(ctx); self.other_modal(ctx);', 1))

    def test_notebook_keeps_its_unix_guard(self):
        call = 'self.notebook_panel.show(ctx);'
        self.rejected(MAIN.replace('#[cfg(unix)]\n        ' + call, call, 1))


if __name__ == '__main__':
    unittest.main()

