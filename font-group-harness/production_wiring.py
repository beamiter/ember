"""Check the real Files renderer's current-frame font ownership, not a literal.

This is a narrow Rust-source integration guard, not a Rust parser. Literals and
nested comments are opaque so documentation cannot satisfy executable wiring.
"""
import re

RAW_STRING = re.compile(r'(?:br|r)(#*)"')
CHAR_LITERAL = re.compile(r"'(?:\\.|[^'\\\n])'")
TOKEN = re.compile(r'[A-Za-z_]\w*|\d+(?:\.\d+)?|::|->|=>|&&|\|\|')


def _code(source):
    tokens = []
    i = 0
    while i < len(source):
        if source[i].isspace():
            i += 1
        elif source.startswith('//', i):
            end = source.find('\n', i + 2)
            i = len(source) if end < 0 else end + 1
        elif source.startswith('/*', i):
            depth = 1
            i += 2
            while depth and i < len(source):
                if source.startswith('/*', i):
                    depth += 1
                    i += 2
                elif source.startswith('*/', i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            assert depth == 0, 'Unclosed Rust block comment'
        else:
            raw = RAW_STRING.match(source, i)
            char = CHAR_LITERAL.match(source, i)
            if raw:
                end_marker = '"' + raw[1]
                end = source.find(end_marker, raw.end())
                assert end >= 0, 'Unclosed Rust raw string'
                i = end + len(end_marker)
                tokens.append('LITERAL')
            elif source[i] == '"' or source.startswith('b"', i):
                i += 1 if source[i] == '"' else 2
                while i < len(source) and source[i] != '"':
                    i += 2 if source[i] == '\\' else 1
                assert i < len(source), 'Unclosed Rust string'
                i += 1
                tokens.append('LITERAL')
            elif char:
                i = char.end()
                tokens.append('LITERAL')
            else:
                word = TOKEN.match(source, i)
                token = word[0] if word else source[i]
                tokens.append(token)
                i += len(token)
    return ' '.join(tokens)


def _function(source, name):
    code = _code(source)
    starts = list(re.finditer(r'\bfn ' + re.escape(name) + r'\b', code))
    assert len(starts) == 1, f'Expected one real {name} function'
    start = code.index('{', starts[0].end())
    depth = 1
    end = start + 1
    while depth and end < len(code):
        depth += (code[end] == '{') - (code[end] == '}')
        end += 1
    assert depth == 0, f'Unclosed {name} function'
    return code[start + 1:end - 1]


def _top_level(code, match):
    prefix = code[:match.start()]
    return prefix.count('{') == prefix.count('}')


def _block_end(code, opening):
    assert code[opening] == '{', 'Expected a Rust block'
    depth = 1
    end = opening + 1
    while depth and end < len(code):
        depth += (code[end] == '{') - (code[end] == '}')
        end += 1
    assert depth == 0, 'Unclosed Rust owner block'
    return end - 1


def verify_overlay_font_zoom_order(main):
    """Every final modal establishes input ownership before draining zoom."""
    render = _function(main, 'render_ui')
    methods = ('render_floating_panels', 'notebook_panel.show', 'render_vim9_dialog',
               'render_workspace_cli_delete_confirmation',
               'render_terminal_close_confirmation', 'handle_font_zoom', 'sync_window_title')
    calls = [_code(f'self.{method}(ctx);') for method in methods]
    for method, call in zip(methods, calls):
        matches = list(re.finditer(re.escape(call), render))
        assert len(matches) == 1 and _top_level(render, matches[0]), \
            f'{method} must run exactly once at render_ui top level'
    # The Notebook panel is built only on Unix.
    tail = ' '.join([calls[0], _code('#[cfg(unix)]'), *calls[1:]])
    assert render.strip().endswith(tail), \
        'render_ui must finish overlays and dialogs before draining font zoom and syncing the title'
    return methods


def verify_workspace_font_group_wiring(main):
    """All four center modes share the measured, clipped main-font surface."""
    render = _function(main, 'render_ui')
    scopes = list(re.finditer(
        r'ui \. scope_builder \( egui :: UiBuilder :: new \( \) '
        r'\. max_rect \( content \) , \| ui \| \{', render))
    assert len(scopes) == 1, 'One measured center content scope required'
    start = scopes[0].end()
    depth = 1
    end = start
    while depth and end < len(render):
        depth += (render[end] == '{') - (render[end] == '}')
        end += 1
    assert depth == 0, 'Unclosed center content scope'
    body = render[start:end - 1].strip()
    expected = _code('''
        ui.set_clip_rect(content.intersect(ui.clip_rect()));
        theme::configure_workspace_text(ui.style_mut(), self.config.font_size);
        if self.codex_ide_open() {
            #[cfg(unix)]
            if let Some((owner, target, root)) = self.codex_ide_panel.show(ui) {
                if let Err(error) = self.local_preview_panel
                    .open_project_reference(owner, &target, &root)
                {
                    self.status_message = error;
                }
            }
        } else if self.ai_chat_panel.is_open {
            self.ai_chat_panel.show_in_workspace(ui, &self.config);
        } else if self.agent_sessions.workspace_task.is_some()
            || self.sidebar.view == sidebar::SidebarView::Tasks {
            egui::ScrollArea::vertical()
                .id_salt("workspace-task-canvas")
                .show(ui, |ui| self.render_sidebar_tasks(ui));
        } else {
            self.render_terminal_content(ui, ctx, frame_pointer_input_blocked,
                                         frame_selection_input_blocked, frame_companion_input_blocked);
            if trace_terminal_output {
                let pass = ctx.cumulative_pass_nr();
                self.terminal_trace_prepared_pass = Some(pass);
                eva_native_trace::trace_terminal_stage(pass, "terminal_widget_prepared",);
            }
            self.render_reference_rich_canvas(ui);
        }
    ''')
    # The final comma changes layout only. Normalize this exact call suffix,
    # not surrounding tokens or any of the three input gates.
    body = body.replace('frame_companion_input_blocked , ) ;', 'frame_companion_input_blocked ) ;')
    assert body == expected, 'Codex IDE, API, Task and terminal must exclusively render inside the clipped main-font scope'
    assert render[end:].startswith(' ) ; content } ) ;'), 'Center must return its measured content rectangle'
    registration = _code('''self.font_zoom.register_workspace(
        workspace_rect, main_panel.inner, root_ui.layer_id());''')
    assert render.count(registration) == 1 and render.index(registration) > end, 'Register the already-rendered workspace with its measured center'
    return {'routes': ('codex_ide', 'api', 'task', 'terminal'), 'font_group': 'Main',
            'rectangle': 'content', 'exclusive': True}


def verify_files_font_group_wiring(main, workspace):
    sidebar = _function(main, 'render_sidebar')
    owners = list(re.finditer(
        r'let (\w+) = if let Some \( (\w+) \) = (\w+) '
        r'\{', sidebar))
    choices = []
    for owner in owners:
        drawer_end = _block_end(sidebar, owner.end() - 1)
        otherwise = re.match(r' else \{', sidebar[drawer_end + 1:])
        if otherwise is None:
            continue
        dock_start = drawer_end + 1 + otherwise.end() - 1
        dock_end = _block_end(sidebar, dock_start)
        drawer_body = sidebar[owner.end():drawer_end].strip()
        if ':: show_inspector_drawer (' in drawer_body:
            assert sidebar[dock_end + 1:].startswith(' ;'), 'Owner response must be one expression'
            choices.append((owner, drawer_body, sidebar[dock_start + 1:dock_end].strip(), dock_end + 2))
    assert len(choices) == 1 and _top_level(sidebar, choices[0][0]), 'One live Files dock/drawer owner required'
    owner, drawer_body, dock_body, choice_end = choices[0]
    response, drawer_rect = owner[1], owner[2]
    # Files and navigation choose distinct stable IDs but retain the same
    # measured renderer/response. The literal bodies remain opaque tokens.
    drawer_id = r'(?:LITERAL|if files_inspector \{ LITERAL \} else \{ LITERAL \})'
    drawer = re.fullmatch(
        r'(\w+) :: show_inspector_drawer \( (\w+) , ' + re.escape(drawer_rect) +
        r' , ' + drawer_id + r' , (\w+) , & mut (\w+) ,? \)', drawer_body)
    assert drawer, 'Drawer must call the shared renderer on its actual rectangle'
    namespace, root, frame, renderer = drawer.groups()
    assert namespace == 'reference_workspace', 'Drawer must use the registered native helper'
    dock = re.fullmatch(
        r'\w+ \. resizable \( false \) \. exact_size \( \w+ \) '
        r'\. show_separator_line \( false \) \. frame \( ' + re.escape(frame) +
        r' \) \. show_bounded \( ' + re.escape(root) + r' , & mut ' + re.escape(renderer) + r' \)',
        dock_body)
    assert dock, 'Dock and drawer must call the same single renderer'
    renderers = list(re.finditer(r'let mut ' + re.escape(renderer) + r' = \| ui : & mut egui :: Ui \| \{', sidebar))
    assert len(renderers) == 1 and _top_level(sidebar, renderers[0]), 'Shared renderer must be one live closure'
    rects = list(re.finditer(r'let (\w+) = ' + re.escape(response) + r' \. response \. rect ;', sidebar))
    assert len(rects) == 1 and _top_level(sidebar, rects[0]), 'Font rectangle must come from the actual owner response'
    rect = rects[0][1]
    registrations = list(re.finditer(
        r'self \. font_zoom \. register \( ' + re.escape(rect) + r' , ' +
        re.escape(response) + r' \. response \. layer_id , font_zoom :: FontGroup :: Ui ,? \) ;', sidebar))
    assert len(registrations) == 1 and _top_level(sidebar, registrations[0]), 'Files must register its actual response layer as UI'
    assert choice_end < rects[0].start() < registrations[0].start(), 'Register the current, already-rendered surface'
    helper = _function(workspace, 'show_inspector_drawer')
    assert '. order ( egui :: Order :: Middle )' in helper, 'Drawer must retain its actual modeless layer'
    assert '. show ( & ctx , | ui | {' in helper, 'Drawer must return its Area response, not the parent layer'
    return {'owner_response': response, 'rectangle': rect, 'renderer': renderer,
            'dock_and_drawer': True, 'font_group': 'Ui', 'layer': 'owner response'}

