# ember

新版 Shared Eva 默认启用，由 JWM 随图形会话启动共享协调器。Anvil、Forge、Ember、Frost 和已启用共享模式的 Aether 连接同一协调器。设置 `eva_companion_enabled = false` 并重启窗口可关闭。旧本地 Organism 仅在显式关闭 Shared Eva 后使用。

想遛一遛 Eva？点右上角的 **Eva**，勾选 **Follow mouse**，关掉面板后在本地终端里移动鼠标。无需按住鼠标键。Eva 会追到光标旁，靠近边缘时会换边。移出终端区或取消勾选就恢复平常的显示方式。开关只在当前窗口生效，默认关闭，不影响跨窗口跟随。静态或系统减少动画时，位置直接更新。

常驻角色会根据可用空间切换 40×22、16×6 和 9×4 三档尺寸。缩放时保留当前动作，最小一档也能完整显示任务标记。连接支持任务状态标记的协调器后，Eva 会用 `RUN`、`REVIEW?`、`FAIL`、`OK` 区分当前任务的运行、待审阅、失败和短暂成功反馈。运行中的点不代表完成进度。等待审阅时 Eva 会睁大眼睛。任务失败后，雨点会停，失败标记会保留到状态变化。旧版协调器仍可显示普通姿势。

Eva 工作卡提供十段全屏 ASCII 动画。选 **Paper plane** 看 Eva 追着纸飞机转头，选 **Rain shelter** 看它撑伞躲雨。按 **Esc** 可提前返回。舞台会随窗口大小切换布局。播放中开启减少动态效果会停在当前姿势，到时自动退出。表演使用当前皮肤，不会发送对话或运行命令。

Eva 的 Chat 工作卡提供原生 **Project plans**。先在 **Continue in another window** 为当前 pane 设置共享项目 scope，再刷新计划目录。可以编写节点、角色和依赖，审阅图与执行证据，绑定当前 Eva 建议后单独批准，并确认退休所审阅的计划。**Transfer plan control** 展示精确接收地址与一次性代码，供同项目的已连接窗格明确移交控制。任务创建、启动、权限审批和验证继续使用现有任务界面。

原终端关闭后，可在 Mission 仓库内打开本地终端，从 `jsh context search` 取得失败记录的 review reference，在 Eva 的 **Review a captured failure from an earlier terminal** 中选择 **Review archived failure**。核对脱敏日志及来源，再输入问题并选择 **Send reviewed materials**。发送前会重新检查原记录、当前目录、Eva 对话及 Mission 修订。

ember is a Linux terminal emulator written in Rust. It combines an egui
desktop shell with a WGPU text pipeline, a built-in VTE/ANSI parser, tabs,
split panes, searchable scrollback and Kitty protocol extensions.

The project is under active development. It is useful as a daily terminal for
testing, but compatibility with every TUI and escape sequence is not yet
claimed.

## 用手机操作终端

Linux 下使用带有 `terminal` 子命令的 `jwm-remote`。在可信 Wi-Fi 内用同一用户启动共享，手机扫码并输入 8 位配对码，即可查看已打开的 Ember 标签。

```bash
jwm-remote terminal serve --apps ember --allow-lan
```

新版手机页面在只读时可点顶部放大镜暂停并查找画面，关闭查找即可恢复实时输出。启用输入后，点键盘按钮可固定方向与翻页键，输入框上方会显示草稿的 UTF-8 字节数。连接恢复后请重新核对目标。

需要操作时加 `--allow-input`，再在手机上核对目标并启用输入。输入直接送到选中的终端，可能以当前用户身份执行命令。电脑按 Ctrl+C 停止共享。敏感会话可用 `JTERM_REMOTE=off ember` 单独启动。跨网络或跨机器使用请看[五终端公网中继与手机配对](https://github.com/beamiter/jwm/blob/HEAD/docs/terminal-remote.zh-CN.md)。

## 跨终端共享一个标签

Linux 上需要支持 `terminal session` 的 `jwm-remote`。如果本机已运行五终端手机服务，可以直接使用。否则，在一个单独的终端运行 `jwm-remote terminal session serve`。要允许协作者输入，启动服务时加 `--allow-input`。

1. 右键单击要共享的 Ember 标签，选 **Share to Pool / Manage…**。分屏时只共享选中的窗格。核对预览，选 `1` 只读、`2` 提案或 `3` 编辑。编辑允许以你的账户执行命令，需输入 `edit` 确认。回车接受默认会话名。
2. 在管理页点 **5 补齐**，其余四端中缺少的镜像会在本机打开。只想开 Frost 时，点 **Frost** 或输入 `frost` 并回车。也可用 ↑↓ 选择、Enter 确认。请保持源标签运行。
3. 镜像顶栏显示「直接输入」时，按键会发往源窗格。`Ctrl+O` 查看成员和按键，在信息页按 `Tab` 可切换「本地只看」，按 Esc 返回。`Ctrl+T` 申请或释放专注输入，`Ctrl+G` 切换到提案板，默认回车只发布想法。`Ctrl+Q` 仅断开当前镜像。在普通标签用命令启动镜像时，可按 `Ctrl+]` 离开，避免触发窗口关闭确认。
4. 要结束共享，在原标签重开 **Share to Pool / Manage…**，选择结束并按提示确认。单独关闭管理标签不会结束共享。

**接入共享池**　右键普通标签，选 **Probe Session Pool…**。等待配对设备响应时，可先接入本机会话。按 `/` 或 `Ctrl+F` 筛选，例如输入 `app:ember is:free` 并回车，查找有空位的 Ember 会话。点一行直接接入，或用 **m** 多选、**s** 核对、**o** 分窗口打开。按 **r** 刷新时保留仍可接入且来源、发布入口和权限未变的勾选。输入只发往聚焦的镜像。

**跨设备共享**　配对后，在源标签的共享预览中选 **v 公网只读**、**t 公网提案** 或 **w 公网可控**，核对设备后确认。提案权限允许讨论，不能执行命令。两端升级 `jwm-remote` 后，每条发布最多同时接入 4 个公网镜像。单独的中继邀请仍限同时接入 1 个镜像。选 **x** 撤回公网发布，保留本机共享。参见[共享池配对与多选](https://github.com/beamiter/jwm/blob/HEAD/docs/terminal-session.zh-CN.md)。

**回看画面**　镜像中按 `Ctrl+N` 回放本机暂存的最近画面，←→ 逐帧查看，按 `/` 跨帧搜索，Enter 跳到原画面的命中位置，Esc 返回实时画面。`Ctrl+F` 搜索输出，↑↓ 切换匹配行，PgUp 加载更早的历史。新版源窗格支持 Shift+← 等组合键。

**指定主笔**　镜像按 `Ctrl+O` 查看连接编号。源端在管理页选 **g** 再选 **w**，选中一位在线编辑者，核对编号后输入 `writer`。仅该连接可以向共享终端输入。主笔离开时自动暂停共享输入。在成员页选 **a** 并输入 `edit` 取消指定，保持原有暂停状态。

**管理成员**　源端管理页选 **g**，再选 **l** 锁定接入。已有连接继续工作，新连接和重连都会被拒绝。锁定后可选中单个连接并输入 `remove` 移除。在成员页选 **u** 并输入 `open` 解锁，仍有效的邀请和发布可再次使用。

要暂停镜像和 agent 输入，在源端管理主页选 **p**。选 **u** 并输入 `edit` 恢复。镜像显示「输入已恢复」后按 Ctrl+G 继续。选 **+** 可以给当前共享续时。

### 从命令行打开其余四端

在同一账户的图形桌面另开一个 shell，逐行运行。按应用、PID 和窗格号核对源标签，用列表中的窗格 ID 替换 `PANE_ID`，再用共享回执里的会话 ID 替换 `SESSION_ID`。已有共享可跳过第二行。

```bash
jwm-remote terminal session list
jwm-remote terminal session share PANE_ID --role edit --minutes 120
jwm-remote terminal session open SESSION_ID
jwm-remote terminal session status SESSION_ID
```

只有一个 Ember 共享时也可以用 `jwm-remote terminal session open ember`。默认跳过在线的同名终端，显示名由参与者自报。加 `--to frost` 另开一个 Frost，加 `--to all` 另开四个窗口。对照源标签的新输出确认同步，详见[核对在线成员和排列窗口](https://github.com/beamiter/jwm/blob/master/docs/terminal-session.zh-CN.md#从当前标签打开其余四端)。

## 启动与输入

运行 `ember --help`（或 `ember -h`）查看启动选项，运行 `ember --version`（或 `ember -V`）查看版本。单独使用这些选项时，Ember 输出信息后立即退出，无需图形会话，也不会加载用户配置或恢复终端。

运行 `ember --terminal` 在当前目录直接进入 Shell，也可用 `ember --terminal "$HOME/项目"` 指定已有目录。目录名以 `-` 开头时用 `ember --terminal -- -demo`。这个窗口跳过欢迎页，不恢复或覆盖上次的会话布局。窗口里的本地 shell 运行 `vim` 时使用终端显示，仍会加载自己的 vimrc 和插件。随时可手动打开 Vim9 IDE。该选项单独使用，不改变已保存的设置。

在 JVide 的「终端」面板点 Ember 这一行的「新窗查看」，可以在新窗口只读查看磁盘文件。
也可以执行 `jvide --host ember --view --at 42:8 -- src/app.py`。原窗口保留未保存的编辑。

`ember -d DIR -e PROGRAM [ARG...]` 在新窗口的首个终端直接启动指定程序。
目录可省略，长选项为 `--working-directory` 和 `--execute`。
程序后的参数原样传入。该窗口不恢复或覆盖已保存的布局，新标签仍启动常规 shell。

在本地交互式 shell 里执行 `jvide --tui 文件名`，兼容的 JVide 会把文件名与状态标记显示在标签页和窗口标题中。
工作区标题、顶部标签和侧栏会按实际字体宽度保留状态标记和文件名开头。
窄标签先收起 `JVide` 前缀。比如 `JVide [E+] · 订单明细.tsx` 可以缩为 `[E+] 订….tsx` 或 `E+订….tsx`。
文件名末尾带编号时，只要宽度允许，标签会保留完整编号和扩展名。例如，两个文件都带有 `[E+]` 标记时，`report-001.ts` 和 `report-002.ts` 可分别显示为 `E+r…001.ts` 和 `E+r…002.ts`。
再窄时优先显示文件名开头，方便区分多个同类型文件。悬停可查看完整文件名和标记含义。
带有 `[+]`、`[*]` 或 `[SH*]` 的标题用主题强调色提示未保存的修改。`[SH]` 使用普通文字色。
文字颜色会随背景调整。

退出 Vim 后恢复原来的标题，手动重命名和隐藏标题仍优先。宿主通过 `JTERM_JVIDE_TUI=title-v1` 告知 JVide 可以保存和恢复窗口标题。该标记不会传给原生 IDE、远程连接启动器和一次性命令。要关闭标题同步，可在 `~/.vimrc.before` 中添加 `let g:jvide_terminal_title = 0`。

从 tmux、screen、Zellij 或编辑器内嵌终端直接运行 `ember --terminal`，
新开的本地交互式 shell 会移除外层终端的会话标记。JVide 可以直接同步新窗标题和明暗。
SSH 会话、显式命令和为子进程单独指定的环境变量保持原样。

在 JVide 文件栏点「终端」再选「内嵌」，也可按 `Space vT s`。标题变为 `JVide [SH]`。有可公开显示的普通文件尚未保存时，
标题为 `JVide [SH*]`。这两种标题都不含文件名、目录或命令。窄标签可缩为 `SH`、`SH*`，
极窄时优先保留星号。悬停可查看含义。按 `F8` 隐藏终端后恢复编辑标题。
要关闭这两种标记，在 `~/.vimrc.before` 中设置 `let g:jvide_terminal_title_shell = 0`。

运行测试或构建后，点内嵌终端标题里的「导入报错」。在诊断栏点「原终端」或按 `s` 可回到同一进程，按 `F8` 返回列表。
点「刷新」重新读取输出，点「清除」收起这批诊断。旧结果仍保留在列表历史里。
从源码窗口按 `Space vj` 回到 quickfix 对应的终端，按 `Space vg` 刷新报错，按 `Space vx` 清除这批报错。
操作当前窗口的位置列表时，分别使用 `Space vJ`、`Space vG`、`Space vX`。

编辑文件时，JVide 显示当前文件名，最多带一个状态标记。`[+]` 表示当前文件有未保存的修改。
当前文件未修改时，若其他可公开显示的本地文件有修改，标题会显示 `[*]`。
这两种标记都未显示时，`JVide [RO] · main.rs` 表示 Vim 为当前文件设置了
`readonly` 或 `nomodifiable`。在 `~/.vimrc.before` 中设置
`let g:jvide_terminal_title_readonly = 0` 可隐藏 `[RO]`，设置
`let g:jvide_terminal_title_others = 0` 可隐藏所有标记中的星号。

`JVide [E] · main.rs` 表示当前文件有终端报错，`[W]` 表示有警告。JVide 只检查当前 quickfix 列表和当前窗口位置列表中已导入的终端诊断。
同一文件有多条诊断时，错误优先。标题不含诊断正文。
编辑后仍会显示诊断，`[E+]`、`[W+]` 表示当前文件未保存，`[E*]`、`[W*]` 表示另一个文件未保存。
窄标签可缩为 `E+` 或 `W*`，只够一个字符时保留 `+` 或 `*`，颜色仍表示诊断级别。悬停可同时查看两种状态。
在 `~/.vimrc.before` 中设置 `let g:jvide_terminal_title_diagnostics = 0` 可隐藏诊断字母，保留未保存标记。

Ember 会复核 JVide 自动标题。收到以点开头的文件名、`id_ed25519` 等凭据名或 `client.pem` 等密钥文件名时，只显示 `JVide`。如果传来的文件名带有目录、不可见格式字符或超过 48 个 Unicode 字符，也会隐藏文件名和状态标记。普通 Shell 标题和手动命名保持原样。

本地交互式 shell 启动时还会按终端配色设置 `JTERM_JVIDE_BACKGROUND=light` 或 `dark`。JVide 启动时据此选择浅色或深色背景。使用支持 OSC 回报的新版 Vim 和内置 Spacemacs 配色时，切回编辑窗口会重新读取当前窗格的明暗。旧版 Vim 可新开标签页获取更新。若希望固定背景，可在 `~/.vimrc.before` 中设置 `let g:vimrc_background = 'dark'` 或 `'light'`。

编辑本地文件时，按 `Space vt` 在项目根目录打开新的 Ember 窗口。按 `Space vT` 或执行 `:JVideTerminals` 可选择五个终端之一，按 `Tab` 切换项目根目录与当前文件目录，按回车打开新窗口，按 `Esc` 返回编辑。也可按 `s` 在 Vim 内打开该目录的本地 shell，用 `F8` 隐藏或恢复会话。

打开空白 Block 终端就可以直接输入，第一条命令仍由底部的 Shell 处理。
点击 **Use this shell** 可收起欢迎区，继续使用当前终端。**Connect over SSH**
打开远程主机选择或配置提示，**New shell** 在新标签中打开终端。
可用空间不足时显示精简提示。开始输入后，引导会自动消失。

点欢迎页右上角的主题名打开四列三行的十二款壁纸预览，点旁边的箭头可以快速切换。也可从 **Settings → Appearance → Wallpaper** 选择。Ember 会记住你的选择。配置项 `welcome_theme` 使用小写主题名，例如 `welcome_theme = "aurora"`。 鼠标悬停或用方向键浏览时，大背景会同步预览。点击或按 Enter 才会保存，Esc 取消并恢复当前壁纸。

默认的 **Winter** 会飘雪，**Christmas** 有在雪地上走动的驯鹿，**Aura** 的四色光晕每 6.4 秒完成一次呼吸。你还可以选 **Rain** 雨夜玻璃、**Aurora** 极光、**Sakura** 樱花、**Ocean** 深海、**Meteors** 流星雨，或让 **Daylight** 根据本地时间切换晨昏和昼夜。

**Dunes** 展示暮色沙丘与流沙，**Fireflies** 展示林间萤火，**Orbit** 展示行星与星轨。配置名称分别是 `dunes`、`fireflies`、`orbit`。

移动指针会拨开雪花、带动光晕。打字、滚动和终端持续输出时，壁纸降低刷新率，空闲后恢复。窗口失焦或系统关闭动画时，壁纸暂停运动。Daylight 仍会按分钟更新天空。

默认情况下，Block、Chat、Unified 和 Shell 的工作区会保留较淡的同款背景，跳过欢迎页也生效。取消勾选 **Keep background** 或设置 `workspace_wallpaper = false` 即可仅在欢迎页显示。壁纸在文字和选区下方绘制，不改变终端配色。Codex CLI 等程序进入备用屏幕后，使用默认底色的区域仍能看到壁纸。程序显式指定的 ANSI 彩色底色、反色和选区仍照常绘制。通过 OSC 11 修改整个终端底色时会让出背景。

按 `Ctrl+Shift+P` 打开命令面板，输入 `wallpaper:` 或 `壁纸：` 浏览 12 个场景。每行都有中英文名，**Current** 标出当前选择。输入 `wallpaper:aurora`、`壁纸：极光` 或 `极光` 可直接定位。也可输入部分名称，如 `壁纸：花`。按 Enter 保存场景并显示工作区壁纸，保留已有的动画偏好。按 Esc 取消。指定的场景不存在时，回车不会执行其他命令。

用 `wallpaper:show`（显示壁纸、**Show wallpaper**）和 `wallpaper:hide`（隐藏壁纸、**Hide wallpaper**）控制工作区背景。重复执行同一操作时，显示状态保持不变。这些命令和各场景的英文 ID 都可自定义快捷键，默认不占用按键。

在命令面板（`Ctrl+Shift+P`）中搜索 `壁纸动画`、`切换壁纸动画` 或 **Toggle wallpaper animation**，即可暂停或恢复欢迎页和工作区的动画。也可在设置中取消勾选 **Animate wallpaper**，或设置 `wallpaper_animation = false`。默认开启动画，可为 `wallpaper:motion` 自定义快捷键。

暂停会保留画面，换主题、隐藏再显示壁纸或重启后仍沿用该偏好。壁纸和宠物动画可分别控制。恢复播放时仍遵循系统减少动态效果的设置。Daylight 在静止时仍按分钟更新，日出和日落时湖面的两处倒影会逐渐交替。

命令面板还提供 **Toggle workspace wallpaper**、**Next wallpaper** 和 **Previous wallpaper**，分别支持搜索“切换壁纸”“下一张壁纸”“上一张壁纸”。前后切换会启用工作区背景，并记住场景，跳过欢迎页也可使用。**Copy current directory**（“复制当前目录”）按当前聚焦窗格和会话上下文的隐私规则复制目录，并显示结果提示。四项操作不占用默认快捷键，可选命令 ID 为 `wallpaper:toggle`、`wallpaper:next`、`wallpaper:previous`、`edit:copy_directory`。


Shell、Block、Unified 和 Chat 使用同一套终端配色。双击可选取路径和行号、网址、命令参数或中文词段。按住第二次点击向两侧拖动，可以整词扩展或缩回选区。

## 快速查找与命令历史

| 快捷键 | 用法 |
| --- | --- |
| `Ctrl+Shift+P` | 打开命令面板。点击分类，或输入 `分类：终端 分屏`、`cat:terminal id:block:`。点击 **All** 清除分类，保留搜索词。 |
| `Ctrl+Shift+/` | 打开快捷键帮助。输入 `分类：搜索` 浏览查找操作，或用 `cat:terminal bound:no` 查看尚未绑定的终端命令。切换分类可保留其余条件，点击 **Clear** 清空筛选。 |
| `Ctrl+Shift+F` | 查找终端输出。在查询框里用 `Alt+Home` 和 `Alt+End` 跳到已收集的首末项，用 `Alt+PageUp` 和 `Alt+PageDown` 跳到上一个或下一个有匹配的行。同一行内用 `Shift+Enter` 和 `Enter` 逐项移动。 |
| `Ctrl+Shift+H` | 搜索最近的命令记录。`F2` 筛选失败记录，`F3` 按命令和目录去重，`F4` 限定当前目录，`F5` 重新读取，`F6` 按运行次数排序，`F7` 查找在同一目录中既成功过又失败过的命令。 |
| `Ctrl+Shift+L` | 按显示标题和状态搜索已打开的标签，Enter 切换，Esc 取消。 |
| `Ctrl+Shift+Space` | 快速提取路径、网址、地址、哈希或 UUID。用 ↑↓ 移动，按 `Alt+M` 切换单项，按 `Alt+Shift+M` 批量勾选或取消勾选，按 `Alt+Enter` 复制当前筛选中的勾选项。 |

按 `Ctrl+Shift+L` 打开 **Switch Tab**，也可在命令面板搜索 `Switch Tab`、`切换标签` 或 `切换标签页`。输入已打开标签的显示标题进行模糊搜索，↑/↓ 或 Page Up/Down 选择，`Enter` 切换到目标标签原来聚焦的窗格，`Esc` 取消。此入口只列出标签，不启动命令或进入 AI 模式。默认绑定可在快捷键配置中通过 `session:switcher` 改绑或取消。

搜索外文标签时可用小写字母。例如，输入 `öfn` 可找到 `Öffnen`，输入 `title:проект` 可找到 `ПРОЕКТ`。切换标签和搜索命令历史时，模糊查找词只要含有大写字母，整段就会区分大小写。在切换标签时，`Éd` 能找到 `Édit work`，会跳过 `ÉDIT`。与完整标题仅有大小写差异的结果仍优先显示。搜索历史时，命令和工作目录一起参与模糊匹配。

**组合字符的查找**　切换标签时的搜索、快速提取的筛选和命令历史的模糊查找都能识别 `Café` 的两种写法。最后一个字母可以是 `é`，也可以是 `e` 加组合重音符。重音仍有意义。用 `dir:Café` 筛选时，两种写法的路径都能找到，复制时保留各自的原文。命令历史的精确目录筛选和去重仍按原始记录判断。

**工作流标签**　按 `Ctrl+Shift+M` 后，用 `标签：“发布 说明”` 查找含空格的标签，用 `tag:"QA, EU",ops` 查找 `QA, EU` 或 `ops`。引号内的逗号是标签内容。可以加 `-标签：“仅 测试”` 排除整项。若标签本身是带引号的 `「生产」`，用另一种引号包住它，例如 `-标签："「生产」"`。

遇到同名标签时，可以按 `Tab` 逐条移动焦点，再按 `Enter` 打开当前聚焦的那一项。若标签列表恰好发生变化，请核对结果后再确认。
如果把切换标签改绑到 `Ctrl+Alt` 组合键，当系统紧接着发送 AltGr 字符时，该字符会留给当前输入框或终端。

可以在标题前加状态条件，例如 `is:pinned`、`is:marked`、`is:split`、`is:private` 或 `is:active`（也可用 `is:current`），前导 `-` 表示排除。`panes:2`、`panes:2+`、`panes:2-4` 匹配完整分屏窗格数量，包含缩放后暂时隐藏的窗格。中文可用 `状态：置顶`、`状态：标记`、`状态：分屏`、`状态：私密`、`状态：当前`、`窗格数：2+` 和 `标题：项目`。以 `title:` 或 `标题：` 开始后，剩余内容全部作为标题文字。

例如，`is:split -is:active panes:2-4 项目` 查找其它有二至四个窗格的项目标签。私密标签仅显示和匹配 `Private`，真实标题与目录不会进入索引。无效、冲突或超长条件会停止切换。列表更新时保留标签成员身份并取消旧确认，真正切换前会再次检查源窗格和目标成员，关闭、重排、隐私或分屏变化不会误跳到同一位置的另一标签。

例如，从日志里勾选几条文件路径和网址后，输入 `类型：网址`。此时清空筛选，原先勾选的路径会重新出现。保留筛选并点击 **Marked JSON** 则只复制勾选的网址，复制成功后面板关闭。复制失败时保留筛选和勾选，方便重试。

要连续选择第 2 到第 5 项，在第 2 项按 `Alt+M` 勾选，再移到第 5 项按 `Alt+Shift+M`。也可以先点起点的勾选框，再按住 Shift 点终点的勾选框。起点取消勾选时，整段也会取消勾选。向上选择同样有效，点击文字会直接复制单项。

**Mark all**、**Invert** 和 **Clear visible** 分别勾选、反选和清除当前可见项，不影响隐藏项。**Clear all** 清除全部勾选。窗口较窄时可在 **More** 或 **Marks** 菜单中找到批量操作。紧凑计数 `1/3` 表示共勾选 3 项，其中 1 项可见。

更改筛选或使用批量按钮会重置起点。没有起点时，范围操作只切换当前项并将它设为起点。`F5` 重新读取终端，保留筛选并清空勾选。勾选和复制勾选项的快捷键在筛选框聚焦时生效，已有的自定义绑定优先。

缩窄窗口不会改变已经打开的列表。重新打开或按 `F5` 时，如果缩窗把 `tests/smoke.rs:58` 截成了 `tests/smoke.rs:5`，快速提取会跳过这一整行。刚好显示到右边界的完整路径和缩窗前已保存的完整命令输出仍可提取。滚动查看历史时，跨行显示的地址需完整出现在窗口里。

看到 **Skipped clipped lines** 或 **Clipped** 时，拉宽窗口，让程序重新显示原文，再按 `F5`。仅拉宽窗口无法恢复丢失的字符。

程序原地更新含旗帜或表情的路径后，按 `F5` 读取新行号和列号。例如，可粘贴 `name:✈️.rs` 筛选并复制 `./✈️.rs:86:9`。本地路径会保留使图形从一格变为两格的表情选择符。孤立或重复的选择符、零宽连接符和双向控制符仍会使整条路径被跳过。

如果路径中的 `🇨🇳`、`✈️` 或 `1️⃣` 恰好出现在自动换行后的行首，即使程序分次输出这个字符，复制时也会保留完整字符和后面的行号。

键帽表情按原文匹配。`name:*️⃣.rs` 只匹配文件名 `*️⃣.rs`，`name:**️⃣.rs` 也匹配 `a*️⃣.rs`。普通 `name:*.rs` 仍匹配所有以 `.rs` 结尾的文件。若字体没有显示键帽外框，可查看结果行的 `* keycap (VS16)` 提示。

键帽可以分次输入。看到 **Incomplete keycap** 时，输入框会保留已输入的内容，暂时隐藏结果并停用复制、勾选和刷新。补全键帽即可继续筛选。若要使用普通星号、井号或数字，在表情选择符后按一次退格键即可。

查找终端输出时，当前匹配靠近窗口上沿，查找栏会移到下方。匹配靠近下沿时，查找栏回到上方。在中间几行连续查找，按钮会留在原位。分屏时以当前窗格里高亮文字在整个窗口中的位置为准。

有多条查找结果时，在查找框按 `Alt+G` 或点击 **Go to…**，输入编号并按回车即可定位。编号从 1 开始，也支持全角数字。按 `Esc` 返回查找框。总数后有 **+** 时，编号仅涵盖已收集的结果。

在终端查找框中，可以直接复制命中内容，保留终端选区和提示符草稿。

| 快捷键 | 按钮 | 复制内容 |
| --- | --- | --- |
| `Ctrl+Y` | **Copy hit** | 当前匹配的原文，保留大小写和完整字素 |
| `Ctrl+Shift+Y` | **Copy row** | 当前匹配所在的物理行，不拼接自动折行的相邻行 |
| `Ctrl+Alt+Y` | **Copy all rows** | 所有命中行，每个物理行一次，内容相同的不同物理行都保留 |
| `Ctrl+Alt+Shift+Y` | **Copy all hits** | 所有匹配原文，包括重复和重叠的字面匹配 |

例如，忽略大小写查找 `warn`，一行中有 `Warn` 和 `WARN`。点击 **Copy all hits** 会得到两项，点击 **Copy all rows** 则得到一整行。批量复制按终端顺序用 LF 分隔，末尾不加换行。

结果不完整、达到 20,000 处上限或复制内容超过 1 MiB 时，批量复制会保留原剪贴板。此时仍可单独复制安全的匹配或行。查询被截短或过滤时请先编辑查询，结果过期或待复制的内容含不安全字符时不会写入剪贴板。

自定义快捷键优先。查询可重做时，`Ctrl+Y` 会先重做，可点 **Copy hit** 复制。输入法正在组词时，请先确认或取消候选。

在命令历史里输入 `under:/work/ember -under:/work/ember/target cargo` 可查找项目及子目录中的 cargo 相关命令，同时排除构建目录。目录名含空格时可写成 `目录树：「/work/我的 项目」`。按 `Enter` 仅回填到提示符，按 `Ctrl+Enter` 复制。

查找反复失败的命令时，输入 `次数：3+`，按 `F2` 筛选失败记录，再按 `F6` 查看各目录中失败至少 3 次的命令。次数按已加载的历史记录计算。`runs:3` 匹配恰好 3 次，`runs:2-5` 匹配 2 到 5 次，`-runs:1` 排除仅运行一次的命令。

按 `F7` 打开 **Mixed** 时，历史面板会自动分组，显示成功和失败次数。再按一次会保留分组。按 `F3` 可展开每次运行。若同时开启 `F2`，由于只剩下失败记录，**Mixed** 会得到空列表。

例如，输入 `次数：3+ 结果：再失败 命令：cargo` 查找命令文本含 cargo、在同一目录里至少运行三次、曾经成功但最近一次失败的命令。`结果：已恢复` 查找曾经失败但最近一次成功的命令。还可使用 `结果：混合`、`结果：全成功`、`结果：全失败`。统计和最近一次结果都只考虑已加载且符合其他筛选条件的记录。

## Codex IDE

点击左侧搜索下方的 [Codex IDE 对话图标](docs/codex-conversation.md#native-codex-ide)，确认项目并启动会话。
从私密标签新打开 Codex IDE 时，项目路径留空，请手动选择目录。
也可按 `Ctrl+Shift+P`，输入 `codex ide`，选择 **Show Codex IDE**。可自定义快捷键 `codex_ide:show`。搜索 `codex cli` 则定位到 CLI 会话列表。
在 **会话文件 → 按提问** 中搜索提问或路径，打开当时的变更，按 `Esc` 返回。
要连续审查最新变更，选择 **仅变更 → 下一未阅**，然后点 **已阅并下一项**。

## 在新标签打开 Codex CLI 或 agy CLI

在非私密的本地终端按 `Ctrl+Shift+P`，搜索 `open codex` 或 `open agy`，选择 **Open Codex CLI in new tab** 或 **Open agy CLI in new tab**。
如果当前显示的是 Codex IDE、聊天或任务，请先返回目标终端。
新标签使用当前终端进程的本地工作目录，直接启动已安装的 `codex` 或 `agy`。不会发送提问，也不会向原终端写入命令。
如找不到程序，请把安装目录以绝对路径加入桌面应用的 `PATH`。远程会话或无法核实本地目录时不会启动。
可自行绑定 `agent:launch:codex` 和 `agent:launch:agy`，默认不占用快捷键。

若想继续最近一次对话，在命令面板搜 `resume codex` 或 `resume agy`。**Resume Codex CLI in new tab** 和 **Resume agy CLI in new tab** 分别在当前本地目录运行 `codex resume --last` 和 `agy --continue`。由 CLI 按自身规则选择会话，可能要求登录或提示没有记录。不会自动发送草稿。可绑定 `agent:resume:codex` 和 `agent:resume:agy`。

## Agent Workspace

在托管的 CLI 会话中按 `Ctrl+]` 可分离当前视图，让进程继续运行。在同一台机器、同一用户
和同一 Workspace 状态目录下，运行 `ember --jterm-live-sessions --table` 查看会话，
或运行 `ember --jterm-reattach --pick` 按编号接回已分离的终端。输入编号再按回车，
按 `Esc` 或 `q` 可取消。Anvil、Forge、Ember、Frost 和 Aether 都支持这两个选项。
如果原进程已经重启或被其他视图接回，请重新打开列表选择。

会话较多时，给上面任一命令加上 `--filter "codex 发布"`。
每个词都要出现在提供方、标题或运行编号中，英文忽略大小写，终端输出不参与筛选。
例如 `ember --jterm-reattach --pick --filter "codex 发布"` 会从 1 开始给匹配的已分离会话编号。
即使只匹配一个会话，也要输入编号并按回车才能接回。

展开左侧 **Agent Workspace**，点带终端图标的 **Codex CLI**，即可只看 Codex CLI 会话。
也可按 `Ctrl+Shift+P`，输入 `codex cli`，选择 **Show Codex CLI conversations**，直接定位到侧栏搜索框。
项目、搜索词、置顶和活动筛选会保留。再点一次 **Codex CLI**，恢复之前的会话类型和提供方。
筛选不会启动或恢复会话。要自定义快捷键，绑定 `agent_workspace:codex`。

左侧常驻会话导航统一列出 CLI 会话、共享 API 对话、任务和普通终端。点击后在中央打开对应的真实终端或原生对话；API 草稿、历史、置顶和阅读位置由共享存储管理。CLI 会话可用 **Ctrl+]** 脱离，并在另一终端界面重新连接同一受管 PTY。任务视图默认开启，显式关闭配置仍保留。

侧栏顶部的 **Agent Workspace** 开关可切回精简终端标签列表，并记住选择；也可在 **Settings → Advanced**、命令面板 **Toggle Agent Workspace** 或配置 `agent_workspace_enabled = false` 中切换。收起整个左侧栏仍使用左侧首个图标或 **Ctrl+\\**。

Codex 任务提供受来源校验的 **Resume native** 和历史分页；Claude 原生任务支持同一 provider session 的多轮继续。原生任务仍由当前 app 进程管理，终端 fallback 不声明转移同一原生会话。完整边界、冲突处理与验证方法见 [Agent Workspace guide](docs/agent-workspace.md)。

在会话侧栏打开远端工作区，连接已验证的 SSH 主机后，在 **Project working set** 输入
远端项目的绝对路径。选择 **View terminal screen** 查看当前画面，或在原端释放写入权后
选择 **Continue terminal here** 续接原终端。可用 **Detach terminal** 交还写入权。
远端需运行支持项目续接的 `jterm-sessiond`。

Eva 协调器支持对话压缩时，可在近期完整对话之外携带更早回合的有界摘录。
工作卡显示压缩回合数，在 **Earlier exchanges used** 中列出原始 turn ID。
会话清理、暂停及来源授权撤销会同步清除相关显示。

## Native Vim9 IDE

使用 Vimrc v17 时，先在 `~/.vimrc.local` 里用 `g:vimrc_tests` 为项目指定测试命令，详见 [pytest 示例](docs/vim9-ide.md#simple-plugin-workbench)。
保存文件后按 **Ctrl+Shift+P**，输入 `>tests`，选择运行光标所在的测试、当前文件或整个项目的测试。
也可以重跑上次测试、查看结果、跳到上一个或下一个失败位置。
测试结果进入 quickfix 列表后，再次打开命令面板，输入 `&failed` 可直接跳到项目内其他文件的匹配项。
最后一行打开完整列表。纯终端 Vim 也可按默认的 **空格 Tn** 运行光标所在的测试，按 **空格 Tr** 查看结果。

Run `ember --ide /path/to/project` (or `ember --ide file.rs`) to open a real
Vim9 editor with a native egui buffer surface and workbench: file navigation,
buffers, saving, project search, asynchronous builds, output and clickable
diagnostics. The **Vim9** title-bar button and **Vim9 IDE: Open Project**
command-palette action open a new editor tab in an existing terminal workspace.
Your Vim configuration, mappings, registers and undo remain Vim's.
Buffer text and `guifg`/`guibg`/`guisp` styles arrive over the authenticated
bridge and are drawn directly with native glyphs, RGB colors, bold/italic and
decorations. Buffer zoom stays local to the editor. A **GUI buffer · RGB**
indicator identifies this path; unsupported Vim views switch explicitly to
the compatible terminal display, with the reason available on hover.
See [the Vim9 IDE guide](docs/vim9-ide.md).

The native workbench includes fuzzy **Quick Open** (`Ctrl+Shift+P`),
**Go to line** (`Ctrl+Shift+G`), protected buffer close, Vim window splits,
keyboard save/search/build actions, and an explicit **Save + Build** command.
Project indexing runs in the background, while modal input stays isolated
from the real Vim editing process.

In Quick Open, type `>` to find editor commands such as Save, Split, Go to
Definition, Hover or Cancel Search. Unavailable commands explain why; Enter
rechecks the current Vim state. Remove `>` to find files, or use `:42` and
`file.rs:42:8` for locations. A literal filename beginning with `>` can be
opened as `./>filename`.

With [Vimrc v15](https://github.com/beamiter/vimrc), type `%config` in Quick
Open to switch buffers or `=unused` to jump to a problem in this file.
Click a match or use **↑ ↓** and **Enter**. The last row opens the full
Simple picker. Try `@main` for document symbols, `#Client` for workspace
symbols or `!retry` for project text. Use `./@main` to find a literal file.
The [Simple workbench guide](docs/vim9-ide.md#simple-plugin-workbench)
lists all prefixes, including `]main` to compare a Git ref, `$fix` to search
commits and `+retry` to search changed files with a matching Vimrc.

**Back / Forward** (`Alt+Left` / `Alt+Right`) follows Vim's real jump list.
Project search adds explicit case, regex, whole-word and file-glob options,
cancellation, and a quickfix source/title indicator. Search settings stay in
the native UI and take effect only when the user runs a search.
Problems use severity labels, project-relative locations and full-message
tooltips. A subtle inner boundary identifies the active Vim split without
moving its text or covering Vim's separator/status rows.

## Highlights

- JWM remote desktop in the command palette (`Ctrl+Shift+P`, **Remote Desktop**).
  Install `jwm-remote` on PATH and enter the host address. Connections default to
  view-only. The panel shows authorized sources, live presentation metrics and
  controls for releasing input and disconnecting. Wayland keyboard and pointer
  control uses the host's one-shot lease for a fixed source.

- WGPU terminal grid rendering with a CPU/Glow fallback
- Tabs, drag-to-reorder, rename, activity indicators and split-layout restore
- Drag a single-pane tab to a target pane edge to merge it as a split, or drag
  a split-pane header back to the tab bar to make it a normal tab. A short tab
  hover previews the destination; cancelled drops never restart or clone a PTY
- Nested horizontal and vertical splits, focused-pane zoom and one-command
  divider equalization; every split starts an independent shell session
- Per-pane status headers with working directory, git branch/dirty state and
  the running command, plus desktop notifications when a long command
  finishes unwatched (OSC 133)
- Unicode width handling, combining characters, ligatures and font fallback
- VT220 selective erase (`CSI ? J` / `CSI ? K`) honors character protection,
  including both halves of wide characters; ordinary clear operations still
  erase every cell, and color/style resets preserve the protection attribute
- Erasing, inserting or deleting characters at a line's right edge cancels
  deferred wrap, keeping the next character on that row without extra scrolling
- Full-scrollback search with auto-reveal navigation, bounded live refresh,
  selection-aware replace, and a continuous-grid
  [semantic command timeline](docs/jsh-semantic-executions.md) (OSC 133)
- Search navigation refreshes changed output before moving, without reusing
  old row coordinates when a match disappears or the active session changes.
  **Reveal match** rechecks a hidden hit before expanding its block.
- With the Find field focused, F3 advances and Shift+F3 goes back. Custom
  bindings take precedence. Both renderers use the preview palette, with
  orange for the active match even where literal hits overlap.
- Closing Find stops the rest of that frame's search shortcuts, so a quick
  Escape/Enter sequence cannot keep navigating an invisible search.
- The command palette confirms the current text after same-frame typing,
  pasting or IME edits; switching to `?` uses the updated AI request. A resting
  pointer no longer overrides keyboard selection.
- The workflow picker opens immediately while templates load in the background.
  Loading preserves the query and original terminal; Enter waits for results,
  and failed refreshes retain the previous library with a Retry action.
- Reopening command history starts a fresh interaction: an old mouse press or
  accessibility action cannot recall a different command from the new list.
- Command history loads in the background without blocking the workspace.
  Queries survive loading, failed reads can be retried, and recalled commands
  stay bound to the terminal where the picker was opened.
- Failed semantic commands expose Fix, Explain, Retry, and Create Agent Task
  actions. Agent tasks retain the selected command's stable source identity,
  bounded C..D rendered-output snapshot and reported cwd. Experimental Codex
  tasks can run through the structured app-server protocol in a descriptor-
  pinned isolated worktree, show agent output and exact display-and-deny
  approval snapshots, continue with bounded review feedback on the same loaded
  provider thread,
  and open a bounded native Git diff review surface. A finished task can rerun
  its exact source command as a separate validation terminal and retain the
  passed / failed / needs-review result on the task card
- Opt-in [command correction](#command-correction) for narrowly classified
  failures: one review card, never an automatic run, verified against this
  host's APT index or executable PATH where it can be, and an AI fallback only
  where command-context sharing is consented to. The engine is
  `jterm_core::command_correction`, shared with the sibling terminals
- The Tasks sidebar distinguishes visible tasks from search matches. **Clear
  filters** resets search and status filters; **Show selected task** restores a
  filtered-out task's details while keeping the same selection. Press **Enter**
  in task search to open the first matching task. Status filters include counts
  for the current search.
- Failed and waiting tasks show a reason preview in the list, with bounded full
  details available on hover.
- The Tasks sidebar can create project tasks from a goal, provider and optional
  validation command. Creation prepares an isolated worktree; starting the Agent
  remains a separate action. A task inspector explains next steps and review
  prerequisites, with explicit human acceptance for goals without validation.
- The [Agent command center](docs/agent-management.md) supports independent
  conversation checkboxes and atomic batches of pin, archive, restore and tag
  changes. Hidden selections stay counted, and failed saves preserve selection
  and editor input. Resuming a conversation that another CLI is observed running
  asks for an explicit **Resume anyway** first.
- **Hide task** moves a finished task out of the Tasks dashboard; **Hidden (N)**
  lists hidden tasks and **Restore** returns one to the state it had when hidden,
  without starting anything. The **Tasks N** tab (and a compact indicator in the
  top bar while the sidebar is hidden) counts tasks that need you; hover for the
  breakdown. **Ctrl+Alt+Shift+T** (`task:toggle`) shows or hides the dashboard.
- [Workflows](#workflows): saved command templates with named parameters, in
  TOML or YAML, opened with `Ctrl+Shift+M`. The rendered command is *inserted*
  at the prompt and never run for you. Discovery, both parsers, validation and
  the template engine are `jterm_core::workflows`, shared with the sibling
  terminals, so one workflow file means the same thing in all four
- Kitty graphics plus user-initiated MIME-aware paste events (OSC 5522)
- Bracketed paste sanitization, multiline paste confirmation and guarded
  clipboard-read protocols
- OSC 8 hyperlinks survive scrollback, selection and reflow. Unsafe or oversized
  targets stay inactive. Detected URLs, IP addresses and file paths follow soft
  wraps and wide characters. If an explicit hyperlink overlaps a detected target,
  the rest of that target stays inactive. Plain log lines skip unnecessary
  scans, and OSC 8 labels can still be plain text.
- A bounded-worker, lazy file sidebar whose scans and pagination never block
  the UI thread; stale slow-directory results are discarded after navigation.
  It browses SSH hosts and Docker containers natively (no sshfs), with
  right-click file operations that work the same locally and remotely
- Built-in/custom themes, live configuration reload and resilient configurable bindings
- Drag either sidebar's inner edge to resize navigation or the Agent/Context/Files
  inspector. Widths are saved after release and restored after window resize,
  hiding/showing panels, and restart. Double-click a grip to restore its adaptive
  default. The inspector can shrink to 96 logical pixels or expand until the
  terminal area reaches 128 logical pixels when docked.
- Bounded PTY channels, parser-work adaptive budgets, viewport-only historical
  reflow and dirty-row GPU uploads
- Crash-safe atomic state writes, bounded session restore, corrupt-snapshot
  quarantine and hardened private lock/journal files

### Block presentation and ASCII organism

Block Mode uses a quiet metadata header above each completed command: outcome,
working directory, time and duration, with overflow and collapse controls
on the right. Commands use the theme's blue; output keeps its terminal colors.
The live input retains its accent border and six-row minimum. Native Block
cards use a small four-pixel edge gap at normal density, without reserving a
full blank terminal row between commands. Metadata rows have no terminal copy, selection or
application mouse origin.

With Shared Eva explicitly disabled, the legacy ASCII Organism is enabled by default; set `ascii_organism_enabled = false` to
disable it. One companion belongs to the window. Switching tabs or split panes
moves that same companion and keeps its mood, personality, and story sequence.
Block and Chat use only fully visible, proven empty space in the active card;
the old permanent status card and its document rows are gone. Normal mode uses
one shared bottom surface. Background panes and unavailable owners never paint
a substitute body. Hover the body for its current state and latest reply.

Its font follows terminal scaling. Full motion uses a restrained 80-second
edge-to-edge wander cycle; hovering holds its position. Calm retains a still
body, and Static keeps the same resting body without greetings or periodic
animation. When a full body cannot fit, it becomes one compact glyph if that
fits safely. `ascii_organism_expanded = false` also selects this compact form.
Typing, selection, composition, images, unsafe clipping and application mouse
ownership hide the body so it cannot cover terminal text.

The shared organism model supplies breathing, blinking, grooming, greeting,
celebration, body language, and attention. Native pose transitions begin from
an actually painted body; typing, source changes, and reduced motion retire
stale geometry. Window life and ambient personality continue across pane
handoffs. The voice temperament is stable for the configuration location; life
state and the story cursor remain volatile and window-local.

Use the command palette's **ASCII Organism** actions to say hello, ask for
company or a short story, or take a break together. These are authored offline
replies in one of four temperaments, with three rotating stories per temperament.
Replies appear in the status area and body inspection. They do not write to the
shell or act on an agent. `organism:company`, `organism:story`, and
`organism:rest` can also be assigned custom keybindings.

Gentle break reminders are optional and disabled by default. Their setting
`ascii_organism_care_enabled` survives a restart. Toggle them from the command
palette (`organism:care_toggle`) and snooze them for
20 minutes (`organism:care_snooze`). The shared window clock counts only focused
local use with recent human input. After 45 minutes it can offer a brief water,
stretch, or look-away invitation during a quiet, available moment. Typing,
protected work, selections, background panes, and modal UI do not admit an
invitation. Static motion does not disable an explicitly enabled text reminder. A five-minute break resets the accumulated time; opening more splits
does not multiply reminders.

Unresolved build/test failures now remain visible as a quiet vigil after the
short error reaction. Repeated failures lower the posture, a successful rebuild
keeps the recovered work company, and a confirmed successful push closes that
loop. An unknown command outcome cannot resolve a failure. These work facts
belong to the observed owner and working directory; changing either resets them.
Changed prompt directory metadata also retires an old vigil after `cd`, before
another command starts.
Hover the single compact or full body to inspect the current behavior and
the creature's qualitative state. Inspection does not spend a greeting or change
its state. Compact chrome now names the current behavior even when space is too
narrow for a complete explanation.

Shell Agent work, review, completion and cancellation feed the same local life
model. Repeated frames do not repeat a phase, and enabling the companion does
not replay phases observed while it was disabled.
Agent-run commands receive quiet acknowledgments; commands typed by the user
retain the companion's ordinary celebration and concern.
Known running commands in other local shell panes also keep the window's life
clock from counting that work as rest, without changing the focused pane's pose.
In Normal mode, the existing bottom companion remains available.

### Chat mode (opt-in)

Select **Settings → Terminal mode → Chat**, or add this to `config.toml`:

```toml
terminal_mode = "chat"
```

Chat is an independent conversation layout alongside Normal and Block modes.
Submitted command cells appear in right-aligned capsules and their output stays
in wide, left-aligned result cards. At a proven shell prompt, the real live
terminal is pinned in a rounded bottom composer while history scrolls above it.
The ASCII companion can use the composer's verified empty space when enabled.
The composer is the existing long-lived shell, so `cd`, environment changes,
Tab completion, shell history, multiline editing, IME, and native keyboard
shortcuts keep their normal semantics. There is no shadow text editor or second
command-execution channel.

The Run button sends one native Enter, never copies or re-pastes the command.
Optional buttons require a supported single-byte key and an idle writer: pending
input, protocol/mouse barriers or native foreground changes refuse the click
without queuing or retrying it. Run also verifies that the actual shell owns the
PTY foreground; an application's OSC prompt cannot authorize it. A successful
write waits for a fresh shell prompt acknowledgment before another button
submission. Native keyboard input, including enhanced encodings, remains available. A running foreground program keeps
all stdin in its native terminal surface, including `read`, password prompts and
REPLs. Interrupt sends Ctrl+C and does not claim the process has stopped. Status
comes from the existing OSC 133 lifecycle. Alternate-screen applications use the
full terminal; Chat returns after exit. Main-screen programs requesting mouse or
image control, or addressing above their output boundary, also retain native
geometry until shell-reported completion and a later safe prompt. This is
recorded during parsing, including transitions within one output batch. Without trustworthy shell boundaries,
Ember keeps native terminal passthrough rather than inventing command bubbles.
Long or shared-row commands retain full-width rendering. Oversized multiline
prompts/menus keep the scrolling terminal instead of being cropped into a dock.

Capsule indentation, inter-message spacing, the footer and the history/composer
split are display geometry only. Selection, copy, search, links, application
mouse reports and click-to-place-cursor use retained raw-cell origins. Dragging
between independently scrolled history and the composer does not select the
hidden text between them. Explicit ANSI styling remains authoritative.

In Settings → Advanced → **New tab · Ctrl+Shift+T**, choose the default for new local
tabs. The top bar switches the current tab and its split panes while keeping
their shells running. Switching tabs restores each open tab’s view.

- **Shell** uses the native grid and an inline prompt.
- **Block** groups commands into cards above the live prompt.
- **Unified** retains command navigation in a continuous terminal.
- **Chat** shows command bubbles above the live prompt.

The command palette also offers **New Shell tab**, **New Block tab**,
**New Unified tab** and **New Chat tab** for a one-off local tab. These actions
keep the current tab and saved default intact. Optional keybinding IDs are
`session:new_shell`, `session:new_block`, `session:new_unified` and
`session:new_chat`, with no default shortcuts.

Set `terminal_mode` to `shell`, `block`, `unified` or `chat`. Older `normal` and
`block_mode` settings retain their existing Block behavior.

**Duplicate** and dragging a pane out to its own tab keep the source view
mode. Dropping a tab into another split uses the destination's mode. A dot in
the terminal list marks unseen output, including output from panes hidden by
zoom.

**Hide Title Details** replaces the tab and window titles with “Private”. It
also hides terminal names in the workspace list and Commands heading, and
omits directories, branches and running commands from split headers and the
optional status bar. Merging tabs keeps details hidden if either tab was
private. Detaching a pane preserves this choice on both tabs. This setting
covers labels only. Terminal output, explicit directory views, rename fields
and saved session data can still contain sensitive information.

Session restore remembers each tab's mode, including its split panes.
When a tab mixes shells with temporary task panes, only the shells return.
They keep their split layout and title privacy.

Use `ember --mode chat` to select the initial tab's presentation for this
launch. Shell, Block, Unified and Chat all accept the same lowercase names
as `terminal_mode`. Ctrl+Shift+T still uses the saved preference.
`ember --mode shell --no-restore` starts a fresh window and leaves your
saved session untouched.

See [Chat mode usage and acceptance checks](docs/chat-mode.md) for fallback details
and the explicit real-PTY test.

### Inline media

The terminal renders OSC 1337 `File=inline=1` in the active pane, including
GIF, animated WebP, APNG, VP8 WebM and short clips such as H.264/MP4 and
AV1/WebM with Linux FFmpeg installed. The decoder accepts only inline data,
up to 4 MiB encoded file bytes. The per-terminal decoded budget is 32 MiB
including audio. Set `JTERM_MEDIA_AUDIO=1` before starting Ember to allow
audio via ffplay. Hardware acceleration is automatic when available and
`JTERM_MEDIA_HWACCEL=off` requests software decoding. The terminal
reuses its texture cache and requests a redraw at each visible frame deadline.

For a longer video, run the matching `stream_media.py` sender **inside Ember**.
It sends a sequence of bounded JTS packets to a single cell placement. The
receiver decodes in the background, samples the audio clock and drops late
frames. In the built-in FFmpeg player, hiding the last visible placement
suspends sound. If decoding continues to progress and the stream is still
live, reopening it within 60 seconds can resume audio at the current position.
The five-second visibility watchdog covers missed renewals without explicit
suspension. The optional VA and host-provided paths manage their own clocks.
For video without an audio track pass `--mute`. The sender uses FFmpeg and
ffprobe on the machine holding the file.

On WGPU, a visible stream uses one persistent texture and one upload for each
new software-decoded frame. Repaints reuse the binding. In Ember's native
window, playback waits for the first decoded picture to reach WGPU present.
An empty poster, discarded layout or observer viewport cannot start the clock.
On software OpenGL, a matching static background also skips its vertex and
index uploads. The Glow fallback
keeps a managed texture and updates its pixels in place. Embedded hosts can
install `TerminalRenderer::set_video_texture_provider` before playback, claim
`jterm_core::inline_media::take_stream_input` in the callback, and return a
`VideoTextureFrame` from a trusted producer on the same WGPU device. The view
samples that GPU texture directly. The bundled FFmpeg decoder emits CPU pixels.

Linux builds can opt into VA decoding and Vulkan DMA-BUF import for long
H.264 and AV1 streams. Build with GStreamer 1.24 or newer and the development
packages for app, video and allocators. Install the VA, parsing and Matroska
plugins, set `app_renderer = "wgpu"` in Ember's config, then run

```bash
cargo build --locked --features vaapi-dmabuf --bin ember
JTERM_MEDIA_EMBER=vaapi RUST_LOG=info target/debug/ember
```

Ember selects a display adapter compatible with the window before requesting
DMA-BUF features. If the request fails, the normal WGPU device is opened on
that adapter. The VA decoder and postprocessor must share its Vulkan render
node. On little-endian systems Ember checks linear AR24 (BGRA) and AB24
(RGBA) independently for DMA-BUF import and linear filtering. It accepts
one full-size plane with the negotiated dimensions, format and stride. The
VA postprocessor converts YUV on the GPU. WGPU samples its exported surface
without a CPU readback or upload.

For experimental direct sampling, set `JTERM_MEDIA_EMBER=vaapi-nv12` instead.
This path needs Vulkan 1.2, WGPU NV12 support and a VA decoder that can
export linear, progressive NV12 with both planes in **one DMA-BUF**. It
accepts even dimensions, limited-range BT.601 or BT.709 SDR and declared
MPEG-2 or JPEG chroma siting. The final egui draw samples Y and CbCr directly
and converts to RGB in its fragment shader. There is no separate
`vapostproc` surface or CPU pixel upload in this path. Driver-internal copies
cannot be ruled out. Tiled modifiers and separate plane fds are unsupported.
If preflight fails, Ember tries the regular VA path before claiming the stream.

Use this opt-in only with an exporter that guarantees exclusive access until
the client releases the buffer. Ember waits for outstanding read and write
fences and rejects duplicate imports of an active DMA-BUF. Neither check can
rule out a *future* decoder read of a reference picture in the decoded picture
buffer (DPB). If the exporter's DPB behavior is unknown, use the separate
`vapostproc` output with `JTERM_MEDIA_EMBER=vaapi`.

Use `RUST_LOG=info` to check the selected path and match events by `revision`.
`VA Vulkan DMA-BUF import active` reports the format and dimensions.
`VA Vulkan stream path` adds the render node, codec and conversion path.
Only `NV12` with `converter=shader` identifies the direct path.
`converter=vapostproc` identifies GPU color conversion to BGRA or RGBA.
The playback clock starts after the owning viewport submits the first video
draw through WGPU. Look for `VA Vulkan DMA-BUF first frame submitted`.
`VA Vulkan stream stopped` reports the stop reason, imported frames, unique
texture submissions as of worker shutdown, replacements, fence retries
and skipped duplicate surfaces.
The retained final frame can be submitted later. These events establish
native submission only. They cannot establish compositor or monitor scanout.

Ember retains each surface through queue completion. Transient producer
fence delays are retried while the playback lease remains live. Compressed
input is read directly into GStreamer buffers. The appsrc queue is limited
to eight buffers and 128 KiB of payload, whichever is reached first. The optional
audio branch uses GStreamer's `volume` plugin and audio sink on the same
clock when `JTERM_MEDIA_AUDIO=1`. Completing a pass without the placement
mutes its audio. While hidden, the worker continues draining the decoder
and retains the latest sample without starting new surface imports. Returning
within 60 seconds can resume a live stream at the current position.
Software adapters, missing plugins and incompatible
devices use the regular player. Set `JTERM_MEDIA_HWACCEL=off` to disable VA.
If negotiation fails after the compressed stream has been claimed, playback
stops because consumed packets cannot be replayed. Each renderer limits VA
probing and playback to four concurrent workers. A completed stream retained
in scrollback releases its worker slot. If playback ends in a hidden tab,
Ember stops the pipeline and audio sink. Per renderer, up to four final
samples can wait separately for the remainder of the 60-second visibility
lease. Returning to the tab allows the worker to import the retained
DMA-BUF without a CPU pixel copy. If the limit or deadline is exceeded,
the last displayed picture remains.

To test device fallback and the first-draw submission gate on X11, run
`cargo test --locked --features vaapi-dmabuf --bin ember native_device_decline_preserves_the_surface_adapter -- --ignored`.
To check both NV12 color matrices using synthetic planes and GPU pixel readback, run
`cargo test --locked --features vaapi-dmabuf --bin ember nv12_shader_pixels_and_following_rgba_draw -- --ignored --nocapture`.
Both tests can use a software Vulkan adapter. Hardware playback still requires
a compatible VA device and real DMA-BUF exports.

Run these sender commands inside Ember.

```bash
python3 ../jterm_core/scripts/stream_media.py --width 42 movie.mp4
python3 ../jterm_core/scripts/stream_media.py --width 42 --av1 movie.webm
```

Run the following checks from the Ember repository. The optional GPU benchmark
reports the previous full egui upload and the persistent texture upload including
a WGPU completion fence. The cached-id timing excludes queue submission.

```bash
cargo test --locked --lib stream_native_import_and_frame_upload -- --ignored --nocapture
python3 ../jterm_core/scripts/native-media-smoke.py target/debug/ember --out evidence --wgpu --stream 34
printf '\033]1337;File=inline=1;width=20:%s\007' "$(base64 -w0 clip.mp4)"
python3 ../jterm_core/scripts/native-media-smoke.py target/debug/ember --out evidence
python3 ../jterm_core/scripts/native-media-smoke.py target/debug/ember --out evidence --wgpu
```

### Kitty graphics compatibility

ember implements the core 7-bit Kitty graphics APC path for direct RGB,
RGBA and PNG transfers (`t=d`, `f=24/32/100`), chunking, queries, placement,
crop, z-order, deletion, cursor movement and ordinary main-screen scrollback.
Malformed, oversized and unsupported requests receive bounded protocol errors
instead of being accepted silently.

The structural half of the protocol is shared with the other jterm terminals
(`jterm_core::kitty_graphics`): control-data parsing, chunk reassembly across
`m=1` continuations, base64 decoding, raw-format length checks and the
pre-decode PNG header sniff, together with the memory caps those steps enforce
(64 MiB encoded, 64 MiB decoded, 16384 px per side, 16 KiB of control data).
Chunked uploads are keyed per image id with a separate anonymous slot, so an
upload for `i=1` is no longer destroyed by an unrelated single-shot transfer
for `i=2`. The image store, placements, deletion, the PNG decoder and the
protocol responder stay in ember, because a reply's dimensions and error text
come from whichever decoder produced them.

The following advanced parts of the
[Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/)
are not currently implemented: file/temporary-file/shared-memory media, zlib,
animation, Unicode placeholders, relative placements and C1 APC. Horizontal
text reflow does not re-anchor images, margin clipping is cell-row based rather
than pixel-exact, and the project-specific alternate-screen text snapshot does
not include images.

## Platform and prerequisites

ember currently targets Linux (X11 and Wayland). Building requires a current
Rust stable toolchain and the native window/graphics development packages used
by winit and WGPU.

On Ubuntu/Debian:

```bash
sudo apt-get install --no-install-recommends \
  pkg-config libfontconfig1-dev libwayland-dev libx11-dev libx11-xcb-dev \
  libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libxcursor-dev libxi-dev libxrandr-dev libxkbcommon-dev \
  libegl1-mesa-dev libgl1-mesa-dev libpango1.0-dev libcairo2-dev \
  fonts-noto-color-emoji ffmpeg
```

On a minimal Ubuntu 24.04 or 26.04 X11 installation, ember loads
`libxkbcommon-x11-0` at startup. The prebuilt binary needs this runtime package
as well as a graphics driver. This software-rendering configuration was tested
on both releases.

```bash
sudo apt-get install --no-install-recommends \
  libxkbcommon-x11-0 libegl1 libegl-mesa0 libgl1 libglx-mesa0 \
  libgl1-mesa-dri libvulkan1 mesa-vulkan-drivers \
  libpangocairo-1.0-0 libpango-1.0-0 libcairo2 fonts-noto-color-emoji
```

Clipboard integration uses the first available backend:

- Wayland: `wl-copy` / `wl-paste` from `wl-clipboard`
- X11: `xclip` or `xsel`

The application still starts if none is installed, but host clipboard actions
will be unavailable.

The experimental native Codex task path additionally requires the currently
audited `codex-cli 0.147.0`, a ChatGPT login from `codex login`, a running
per-user systemd manager, and unified cgroup v2 with `cgroup.kill`.
If native startup fails and its containment is fully stopped, the task card
offers an explicit continuation through the ordinary terminal CLI fallback.

## Build and run

Cargo resolves the engine, protocol, media and session core from
`jterm_core` revision `d509e59b7ce65097f976fb7180fffb2fb7045609`.
The Python sender and test commands above assume a checkout of that revision
in `../jterm_core`. Ember uses the shared session
actor for terminal input and PTY output. Its native PTY adapter handles launch,
and egui applies output to Ember's terminal state.
The history byte allowance scales with the configured scrollback row limit
and stays between 8 MiB and 32 MiB per terminal.

```bash
cargo build
cargo run

# Optimized binary (thin LTO, one codegen unit, stripped symbols)
cargo build --release
./target/release/ember
```

Set `EMBER_SHELL` to override shell detection for one launch:

```bash
EMBER_SHELL=/bin/zsh cargo run --release
```

Bare shell names are resolved through `PATH`; relative paths such as
`./my-shell` remain explicit. Operational warnings are enabled by default.
Enable deeper diagnostics when needed:

```bash
RUST_LOG=ember=debug cargo run
```

## Install with desktop integration

```bash
./scripts/install.sh              # build, then install binary + launcher entry
./scripts/install.sh --binary /path/to/ember  # install a prebuilt binary, skip Cargo
./scripts/install.sh --data-dir /opt/ember/share  # choose the XDG data base
./scripts/install.sh --dry-run    # print every command without changing files
./scripts/install.sh --no-desktop # binary only
./scripts/uninstall.sh            # remove both; configuration is preserved
```

`--binary` suits release archives, CI artifacts, and distro staging: the
installer never invokes the Rust toolchain, yet still installs the binary,
desktop entry, AppStream metadata, and icons through the same tested paths.
The input must be a readable, non-symlink regular file. This path requires
Linux with `/proc/self/fd` mounted and GNU `stat`; the installer fails with a
diagnostic when descriptor pinning is unavailable. Bash does not provide an
atomic no-follow open here. After the file is successfully opened and the
pathname and descriptor are verified to identify the same inode, a later
pathname replacement cannot change the inode copied through that descriptor.
The installed binary mode is always `0755`. A private temporary file is created
beside the destination and GNU `mv -T` replaces it atomically; copy failures or
exit before rename clean up that uncommitted temp and retain the previous
binary. Rename is the binary commit point; a later resource failure does not
roll it back. This requires GNU coreutils `mktemp`/`mv` in addition to the
prerequisites above. It composes
with `--prefix`, `--bin-dir`, `--data-dir`, `--no-desktop`, and `DESTDIR`.
Zero-byte prebuilt files are rejected before the old target changes. Desktop,
AppStream, SVG, and PNG sources are all preflighted before build/write; public
assets use mode-correct same-directory temps and atomic rename too. Under a
non-root packaging `DESTDIR`, repeated separators and lexical `.` components
are collapsed before every existing component from `/` through the staging
root is checked for symlinks. A disguised root link is therefore rejected
before either an install write or uninstall removal, while normal host prefixes
keep their usual symlink behavior. This is an existing-state preflight, not a
guarantee against a component replaced concurrently after the check.

Install and uninstall derive their targets from the same runtime paths: the
binary defaults to `PREFIX/bin/ember`, and the desktop entry and icons live
under `${XDG_DATA_HOME:-PREFIX/share}`. Re-running the installer updates the
same targets. `--bin-dir` overrides only the binary directory; `--data-dir`
overrides the shared-data base (and takes precedence over `XDG_DATA_HOME`).
Pass the same overrides when uninstalling later. `DESTDIR` merely prepends a
packaging root to these absolute runtime paths — the desktop entry's `Exec=`
still points at the runtime path without `DESTDIR`.
Those absolute runtime paths may contain spaces, Unicode and `.` components;
empty values, control characters, and lexical `..` components are rejected.
Only the `DESTDIR` spelling is lexically normalized as described above.

This installs into `~/.local` by default (override with
`--prefix`/`--bin-dir`/`--data-dir`, `XDG_DATA_HOME`, and `DESTDIR` for
packaging):

| File | Path |
| --- | --- |
| Binary | `~/.local/bin/ember` |
| Launcher entry | `~/.local/share/applications/io.github.beamiter.ember.desktop` |
| Icons | `~/.local/share/icons/hicolor/{scalable,128x128,256x256}/apps/io.github.beamiter.ember.*` |
| AppStream metadata | `~/.local/share/metainfo/io.github.beamiter.ember.metainfo.xml` |

That is what makes ember appear in the GNOME/KDE application list with its own
icon, ready to pin. Three details decide whether it shows up at all, and the
installer handles each:

- `Exec=`/`TryExec=` are rewritten to the binary's absolute path (system
  prefixes such as `/usr` keep the relocatable bare name). A desktop session
  fixes its `PATH` at login, so `TryExec=ember` fails and hides the entry
  **completely** when `~/.local/bin` is not on that `PATH`.
- `update-desktop-database` and `gtk-update-icon-cache` are refreshed after
  install and uninstall; a stale icon cache shadows newly installed icons.
  `DESTDIR` builds skip the refresh and leave it to the package manager.
- `StartupWMClass` is `io.github.beamiter.ember`, matching the window's real
  `WM_CLASS`. egui hands the app id to winit as its Wayland window name, which
  also becomes the X11 general class, so both display servers agree — without
  it the shell shows an unbranded window that cannot be pinned.

The window also carries its own icon: `data/io.github.beamiter.ember-128.png`
is embedded in the binary and handed to winit at startup, so `_NET_WM_ICON` is
set even for a bare `cargo run` or a session where the entry is not installed.
The launcher entry covers only windows the shell can match to it.

Verify with `desktop-file-validate <entry>` and `gtk-launch
io.github.beamiter.ember`.

## Configuration

The main configuration is `~/.config/ember/config.toml`. It is created after
settings are saved. Hand-edited values are validated on startup and hot reload;
unsafe dimensions and non-finite/out-of-range numeric values are normalized.

Font sizes are independent: `ui_font_size` controls the sidebar and top bar;
`font_size` controls terminal content in all four modes, including
all split panes. Both use logical points, bounded to 8–72. Old configs that omit
`ui_font_size` inherit their existing `font_size` once when loaded, preserving
their appearance; subsequent zoom and settings saves keep the two sizes separate.
Ctrl+mousewheel adjusts only the group under the pointer, regardless of keyboard
focus. Floating windows and popups block zoom into the workspace beneath them.
The existing font keyboard shortcuts continue to adjust main content.

On Linux the default build preserves grapheme clusters and uses Pango and
**Noto Color Emoji** for color glyphs, including supported ZWJ sequences,
skin tones and flags. The installed font determines glyph coverage. Restart
Ember after installing fonts. `EMBER_EXPERIMENTAL_NATIVE_GRAPHEMES=0` opts
out of cluster capture for compatibility.

With a local engine that supports scalar widths, start a fresh Linux
process with `JTERM_UNICODE_PROFILE=vte` to give each spacing scalar its
own cells. The native renderer retains combining text. This setting does
not change history or clearing. Explicit `EMBER_EXPERIMENTAL_NATIVE_GRAPHEMES`
values take precedence. Older pinned engines log a warning and retain the
default layout.

Both the GPU and CPU grids support single, double, curly, dotted and dashed
underlines (SGR `4:1` through `4:5`).

Example:

```toml
font_family = "JetBrains Mono Nerd Font"
font_size = 14.0              # main content
ui_font_size = 14.0           # sidebar + top bar
font_weight = 1.0
line_spacing = 1.0
padding = 2.0
font_backend = "fontdue"       # fontdue | ab_glyph
font_ligatures = true
subpixel_rendering = false

theme = "dark"
opacity = 1.0
ui_scale = 1.0                 # omit to follow native DPI
app_renderer = "wgpu"         # wgpu | glow (restart required)
gpu_rendering = true

scrollback_lines = 10000
scroll_speed = 3
restore_session = true
tab_bar_position = "top"      # top | sidebar
shell = "/bin/bash"            # optional; EMBER_SHELL has priority
jsh_update_check = "daily"     # startup | daily | never

# AI is off by default. Semantic command context includes the exact command,
# working directory, and captured output. A direct loopback Ollama endpoint may
# attach it locally (an inherited HTTP proxy disables that exemption).
# Anthropic, OpenAI-compatible, and remote Ollama providers require this
# explicit cloud-sharing opt-in before Ember sends it.
ai_enabled = false
ai_share_command_context = false

# Review-first correction card for a narrowly classified failed command
# (command not found, unknown subcommand/option, an APT package name, or a
# correction the failed tool printed itself). Requires ai_enabled as well.
# Locally verified corrections — the host's APT index, the executable PATH, or
# the tool's own suggestion — need nothing else and never leave the machine.
# The AI fallback additionally requires ai_share_command_context, because its
# payload is exactly the failed command, the working directory and a bounded
# sample of that command's output. Nothing is ever executed without an explicit
# review action on the card.
command_correction_enabled = false

# Experimental local task dashboard. Independent from cloud-context consent.
experimental_task_sidebar = true

# Host clipboard policy. Reading is more sensitive than writing.
osc52_clipboard_write = true
osc52_clipboard_read = false
paste_confirm = true

# Desktop toast when a command that ran at least the threshold finishes while
# its pane is not being watched (window unfocused, or a hidden tab).
notify_long_blocks = true
notify_long_block_threshold_ms = 10000

# Git branch/dirty indicator in split-pane headers.
show_repo_strip = true

# Family-wide bottom status bar: working directory, git branch, last command
# status/duration, grid size and tab position. Same key in every jterm.
bottom_bar = true

# Click the prompt to place the shell caret (arrow-key synthesis). A press
# that leaves the cell is a selection drag and never moves the caret.
click_moves_cursor = true

# Command-card chrome (Warp-style): theme-relative cards, a colored outcome
# stripe and a status badge per OSC 133 command block. Running blocks show a
# compact live elapsed-time badge when it fits without covering terminal text.
# A badge that does not fit steps down through shorter spellings (dropping the
# finish clock, then the lifecycle qualifier, then the duration, finally to the
# short outcome label) and then through smaller font sizes, so a small font or
# tight line_spacing no longer drops the outcome — and the exit code — whole.
# When a long block's own prompt row scrolls above the viewport the badge
# retries on that block's first visible row. Hovering a failed or
# unknown-status card keeps its outcome color and only brightens it; hover
# never repaints a failure in the neutral wash.
# Block Mode reserves only an 8px status/selection stripe before column zero.
# Card menus live in synthetic metadata headers; raw or clipped cards use
# selection toolbar actions and right-click menus without covering text. Normal
# density reserves one real display-only row between distinct command cards.
# Compact removes that extra row and tightens the chrome. Both preserve the
# PTY grid, font metrics and terminal columns; separators never enter copied
# output, searches, or application mouse coordinates.
# Turning block mode off also clears/disables whole-block selection, so arrows
# and Enter retain their ordinary terminal meaning.
block_mode = true
block_compact = false
```

Scrollback is bounded by both `scrollback_lines` and compressed storage per
terminal. The default byte allowance is 8 MiB. Larger configured row limits
increase the allowance up to 32 MiB. Dense rows can exhaust the byte allowance
before reaching the configured row limit.

### Block workspace

Block Mode adds a stable workspace strip for browsing command history. Search,
previous/next block navigation and **Go live** are discoverable above the terminal;
selecting a block reveals its status, selected count and copy/reuse actions without
changing the terminal viewport height. Narrow panes move secondary actions into menus.

- Click a command header or its left status stripe, or press **Ctrl+↑**, to select a completed block
- Use **↑ / ↓** to navigate and **Shift+↑ / Shift+↓** to extend a range
- **Review** opens selected blocks in terminal order, with full retained command text, cwd,
  outcome, duration, lifecycle evidence and bounded captured output. It stays directly
  available at 360px pane width; smaller panes retain it in **Actions**
- **Copy commands** copies exact original commands in terminal order, independently of
  prompt readiness. It validates all captured identities, text and order again before
  one clipboard write; incomplete, truncated, inexact, unsafe or evicted commands reject
  the whole batch. Copy and review insertion are bounded to 64 blocks / 256 KiB including
  command separators. Larger selections remain inspectable; select a smaller range to copy
- **Compare output** compares exactly two selected completed command blocks, with the
  earlier run as **Before** and the later run as **After**. Review shows both commands,
  working directories and outcomes alongside added/removed lines. **Block output** and
  **Comparison** switch between the retained output and the comparison without losing the
  selection; **Copy comparison** copies the labelled report. Missing snapshots cannot be
  mistaken for empty output, and a changed or evicted snapshot invalidates the old report
- **Export selected Markdown / JSON** writes only the selected blocks in terminal order.
  The document records its selection scope, command provenance, status, duration, cwd and
  missing/truncated output; unselected history is excluded. Files are saved privately as
  `selection-<timestamp>.md` / `.json` in Ember's data directory under `exports/`, with
  collision-safe publication. The status bar shows the saved path. Export uses the same
  captured snapshots as Review, without reconstructing missing output from current rows
- **Fill prompt** and card-menu insertion open this review before **Insert at prompt**;
  **Enter** keeps the existing direct, guarded selection-insertion shortcut outside review.
  Inside review Enter never inserts; use the explicit button. Insertion uses the current
  shell folder and never changes directory or submits the command
- **Escape** clears selection, or returns keyboard focus from a block control to the terminal
- Completed cards with a visible metadata header have an overflow menu there.
  Select any completed card to reveal **Actions** above; right-click or **Shift+F10**
  on the selected block opens its full card menu
- Card menus group **Copy & share**, **Reuse**, and **Organize & navigate** actions, with command,
  working directory and completion status shown together
- While reading history, new retained completions are counted without moving your view;
  **Go live** returns to the editable prompt, including when output is collapsed
- Review follows terminal-owned block identities. Evicted blocks cannot silently retarget
  a reused shell id; closing review preserves your position and restores its invoking
  block control when still present, falling back to terminal focus when unavailable
- **Collapse selected output** and **Expand selected output** apply to the whole explicit
  selection, including sparse selections and selections larger than the command-copy
  limit. Review reports collapsed, available and unavailable output counts. The same
  actions are in **Actions**, the command palette, and directly on wide workspace strips
- Batch output actions revalidate every captured identity before one projection change.
  A missing block rejects the whole batch; a retained block without exact output rows is
  skipped and counted. Running blocks and full-screen applications keep their geometry
- Commands and output show escaped control/bidi characters, explicit missing/truncated
  snapshot notices, and a 256 KiB display cap per text pane. Output is a retained snapshot,
  not a claim that every original byte is available

Terminal text remains selectable independently of whole-block selection. The compact stripe
never covers terminal cells and its width stays fixed while scrolling. Raw/shared-row or
clipped cards retain stripe selection, right-click, workspace actions and keyboard navigation. Run-again actions
continue to use Ember's existing exact-command and safe-replay checks.

For headless layout review, set `EMBER_UI_SNAPSHOT_DIR=/tmp/ember-ui` and run
`cargo test --bin ember block_workspace_offscreen_visual_smoke` and
`cargo test --bin ember block_review_offscreen_visual_and_escape_reopen`. The fixture checks
wide/narrow hit targets and exports the real egui/CPU-terminal meshes for idle,
empty, failed, collapsed, multiple-selection and running states, plus dirty-prompt,
unsafe, Unicode and copied-feedback reviews. Real egui action tests check clipboard output,
focused Enter rejection and footer bounds. These CPU captures complement
native window/GPU testing; they do not replace it.

Large reviews resolve their ordered identities with one history scan. Clipboard previews
validate command size without assembling discarded clipboard payloads, while the active
command/output display reuses its escaped text until the exact retained source changes.
Output-fold availability follows the terminal's ownership revision, so an unchanged
review does not rescan every selected output range on every frame.

Comparisons are computed only on request, cache the exact source snapshots, and render
visible diff rows. The shared comparison engine bounds each input to 256 KiB / 4096 lines,
alignment to 1,048,576 cells and the report to 512 KiB; partial captures and coarse or
clipped comparisons are labelled. Selection export retains the existing 16 MiB source
and 64 MiB serialized-document limits and runs file I/O outside the UI thread. Compare
and export also appear in **Actions** and the command palette, and can be assigned to
`block:compare_selected`, `block:export_selected_markdown` and
`block:export_selected_json`. They do not submit commands or change the current shell
folder, and introduce no default shortcut conflicts.

Completed records use `jterm_core::block_contract` only after Ember has merged
OSC 133 metadata with its bounded screen reconstruction. Card badges,
failure markers/navigation, and the Commands sidebar consequently agree that a
blank/background record carrying a nonzero raw status is not a failed command,
while a real command with no reported status remains unknown rather than
success.

Completion provenance is tracked separately from exit outcome. A matching
OSC 133 `C`/`D` lifecycle is healthy; a command whose `D` is lost is closed at
the next prompt boundary with an `inferred` badge, no invented exit code,
duration, or finish time. Malformed or mismatched ids, plus retained/recent
stale or duplicate execution ids, cannot close a different live block.
Inferred events may release a locally correlated Agent wait, but are excluded
from desktop completion notifications
and the durable execution journal. Context menus explain degraded lifecycles,
while Markdown and JSON copies expose completion provenance explicitly.

Whole-block interaction applies only to completed records. A plain click on a
command header selects that card; `Shift+Click` on any finished row extends a
contiguous range and `Ctrl+Shift+Click` toggles one card. Plain output clicks,
drags, double-clicks, and triple-clicks remain native terminal text selection,
and text selection takes precedence over whole-card copying. Right-click uses
the pressed card as a stable target and exposes selection-aware copy/reinput,
**Run Again** / **Retry**, search, bookmark, Agent, JSON-copy, navigation, and
**Collapse Output** actions. Re-execution is offered only for a single block
whose exact command the shell reported (`command_exact`, not shortened);
reconstructed or truncated commands are display-only and never authorize a
run, and a range keeps Reinput as its batch path because running a reviewed
list is not the same as reviewing a run. Prompt readiness, bracketed paste,
pending input and multiline refusals are reported by the shared replay guard
through the status line, exactly as the Commands sidebar's "Run again" does.
Collapsing a finished block replaces only its projected output rows with one
expandable summary row; the raw terminal history, search index, captured output,
and PTY bytes remain unchanged. A normal text selection made while output is
collapsed follows stable retained raw-cell identities across compatible
projection rebuilds, so background output no longer erases the highlight.
Column selections, width changes, effective-collapse changes, evicted endpoints,
trimmed live-grid trailing blanks, and ambiguous reflow still discard it
deliberately instead of silently selecting different bytes. Per-card filtering,
deletion, and file export
are shown as unavailable because Ember's history is one continuous terminal
grid; pretending to delete only metadata would leave the visible terminal bytes
behind.

`Ctrl+Shift+G` opens Block Search 4.4. `Aa` selects case-sensitive matching,
`.*` selects Rust-regex matching, and `W` requires Unicode whole-word matches;
`Ctrl+I` / `Ctrl+R` / `Ctrl+W` toggle the same controls without leaving the
query. `All / Cmd / Out` restricts matching to all text, commands, or output;
`Ctrl+O` cycles the scope, which is applied before the 500-hit cap. Invalid
expressions stay visible as query errors and cannot activate an older result.
Short windows use compact controls and reserve space for the keyboard help;
the result list stays scrollable and virtualized. Compact icons retain their
full tooltips and accessible names. Hover the help line for all shortcuts or a
truncated expression error for its full explanation.
`All / Failed / Slow / Bookmarked / Background` chips also browse their
category with an empty query. Results report the current position and support
wrapping `↑/↓`, `Home/End`, and ten-row `PageUp/PageDown` navigation while
keeping the virtual list aligned. `Enter` reveals and closes; `Shift+Enter`
reveals, keeps the picker focused, and advances only after the record is
revalidated. Even when a result row itself owns keyboard focus, those keys are
accepted only by the picker input pass; the row render path accepts a real
primary-pointer click, standard focused-button `Space`, or a targeted AccessKit
Click, preventing Shift+Enter from revealing twice and then closing without
discarding normal button keyboard behavior. An evicted result stays open,
refreshes, and reports the stale target instead of silently stepping.
Each virtual result row has its own `☆` / `★` bookmark button. Clicking the
star never jumps or closes the picker; exact `Ctrl+Shift+B` toggles the
highlighted hit instead. Both paths validate the current pane, completed-record
generation, hit identity, and live record before resolving the terminal-owned
monotonic sequence. This keeps every command/output hit for one record in sync
and prevents a later PTY-reused record id from inheriting a bookmark. Holding
the chord toggles at most once even if Ctrl or Shift is released before B;
ordinary Shift+B repeats still type normally. If `block:search` itself is
remapped to Ctrl+Shift+B, its close/repeat behavior retains priority over the
picker-local bookmark action. Under the Bookmarked filter,
removing the current record retains the nearest surviving result. Bookmarks are
pane-local and process-lifetime only: session close clears them, while real
`command_records` retirement prunes them behind a deque-version gate. Output
snapshot or scrollback eviction alone never removes one. Accessible result rows
report selected state; every bookmark button is one real focusable AccessKit
control whose name includes its result position and bounded command/output
context as well as its pressed state and action. Tab or AccessKit focus on a
star also selects that row. Keyboard and assistive-tech activation keeps focus
on the same stable star (or the nearest surviving star after a Bookmarked
re-filter), and falls back to the query only when no result remains. Every stale
activation path, including `Ctrl+Shift+B`, recovers that focus after its
anchor-preserving refresh; successful pointer activation retains the established
query-refocus behavior. The picker distinguishes no retained bookmarks from
bookmarks with no indexed command/output text in the chosen scope, independently
of whether the current non-empty query matched. Empty-query metadata browsing
never invents command or output text: `All` / `Out` use the first nonblank
retained output line when no real command is available, and `Cmd` produces no
hit for a commandless record.
Reopening restores the last valid query, matching controls, scope, and
metadata filter for this process only; it is never written to config or a
session snapshot. `Ctrl+U` clears only the query; **Reset** or `Ctrl+Shift+U`
restores every intent control to defaults. Invalid text above 4 KiB is not
remembered, and pointer activation of a control returns focus to the query.
Source
extraction is newest-first with an 8 MiB retained ceiling; the finished
original/lowercase index has a 16 MiB retained ceiling, counting its Vec
allocation, record ids, and every String capacity. Omitted history is reported
as `older blocks not indexed`. Rebuild releases the old cache before extraction,
so it never holds old+source+new indexes together. The lazy iterator must still
materialize the first rejected source (up to the 256 KiB per-record output cap),
and cache admission temporarily constructs one lowercase candidate before
rejecting it; these short-lived candidates are outside the retained ceilings.
Ember currently rebuilds this bounded index synchronously on the UI thread only
when the completed-record version changes; ordinary query/filter edits rescan
the existing cache. A 4 KiB query boundary (including whitespace) and a 2 MiB
regex compiler limit bound pasted expressions. Search hits retain Unicode-scalar
spans, reveal the physical soft-wrap row containing the match when possible
(expanding only the proven owning collapse), and are
revalidated against the pane plus oldest/newest record sequence before Enter,
so deque rotation cannot retarget an old hit. A refresh caused only by a
finalized-record change — a background command completing while the picker is
open — keeps the highlight on the same `(record, line)` row instead of
snapping back to the first result, so Enter cannot fire at a block the user
never chose; editing the query or flipping a case/regex/filter control is a
new intent and deliberately restarts at the top. `Shift+Enter` reveals the
current hit, advances to the next, and keeps the picker open; plain `Enter`
retains reveal-and-close behavior. The result list uses fixed-height virtual
rows: only the visible rows are materialized while keyboard, wheel and scrollbar
navigation retain the full result extent. Keyboard navigation cannot be stolen
by a stationary hover, and a background record refresh that preserves the exact
highlight also preserves the pointer user's current scroll position. Block
Search 3.9 explicitly treats same-length oldest/newest record rotation as a
version change, so count-stable retention can never leave stale results active.
If retention removes the highlighted hit, the nearest surviving old rank is
selected instead of jumping to the first row; a changed query or filter still
starts from the top as a new intent. The visible **Refresh** button and a plain,
non-repeated `F5` share one immediate rebuild path while retaining query and
selection identity; the currently configured `block:search` binding takes
priority if it is remapped onto F5, while other modified F5 chords are not
reinterpreted as refresh. An invalid expression keeps its last valid results
instead of forcing a rebuild.
If a completed record arrives while that expression is invalid, the same-pane
version rebuild is deferred until the intent becomes valid; switching panes
still releases the old pane's cache and result identities immediately.
Matching and refresh controls use their own compact row, leaving the query
editable at the picker's minimum width. When Tab, Shift+Tab, or an assistive
technology moves focus to one of those controls, Enter activates that control
even if the focus move and Enter arrive in the same low-frame-rate input batch;
it cannot be mistaken for a result jump.
Closing the picker with Escape or the current `block:search` binding also owns
the rest of that input frame, so a queued F5 or Enter cannot repopulate or
activate the released results. Holding the opening `block:search` chord does not
flash the picker closed: repeat edges from that physical press are consumed,
and a new non-repeat press still closes it normally.
An empty pane distinguishes “no completed blocks yet” from a shell that has
never reported OSC 133 and points the latter to the jsh installer.

Select a failed row in the **Commands** sidebar (or use its context menu) to
start a fresh Agent task with **Fix**, **Explain**, or **Create task**. The task
never resumes an unrelated saved transcript, remains bound to the source
terminal even when another tab is focused, and refuses to replace an Agent
command that is still running. The failed row's **Retry** action continues to
use the guarded semantic replay path. **Review Diff** opens an egui surface
containing bounded `git status --short` and tracked `git diff HEAD`
output for the current working tree; it may include pre-existing changes.
Untracked paths are listed but their contents are not read into the diff view.
Retry and Agent command execution currently require the recorded cwd to match
an independently observed local shell-process cwd; SSH/tmux-style wrappers
fail closed until Ember has an explicit remote execution backend.

The experimental **Tasks** dashboard can be enabled under **Settings → AI &
Agent** (or with `experimental_task_sidebar = true`). It tracks provider,
normalized lifecycle state, source-command provenance, an isolated worktree,
and either an attached Agent PTY or native provider stream by stable identity
rather than tab position. **Start Codex** first enters a cancellable background
**Preparing** state: registered-worktree verification, descriptor pinning,
launcher trust checks, prompt construction, and the private Codex home never
block the UI thread. Only a matching, still-current task generation under the
current sharing and redaction policy may select the native runtime after
preparation; cancelled, stale, or consent-revoked results destroy their
directory capabilities, credential buffers, and temporary home without
spawning Codex. The provider worker re-proves the descriptor-pinned Git
identity and re-resolves the trusted Codex/Node launch chain immediately before
spawn, so a queued preparation cannot authorize later path or branch changes.
**Start Codex** explicitly selects one native session for the task:
after both AI and command-context sharing are enabled, Ember sends a bounded,
optionally redacted user prompt over Codex app-server's newline-delimited
protocol and consumes structured turn, command, diff, approval, and completion
events. The source cwd is mapped to the same repository-relative directory in
the worktree. Both the root and nested cwd are opened as directory capabilities,
not re-resolved pathname strings.

Completing a turn leaves that same app-server process and provider thread
parked at a live **Ready for review** point. From the task card, the user can
send bounded review feedback to start another sequential turn on the loaded
thread, or choose **Finish Codex**. Overlapping turns and duplicate follow-up or
finish actions are rejected atomically. A live session is capped at 32 turns so
every completed provider turn identity remains remembered and can never regain
authority through bounded-history eviction. Every later turn reuses the same pinned
cwd, writable root, disabled network/environment settings, private Codex home,
and non-accepting approval policy. A new turn invalidates any older validation
result. Validation remains locked until **Finish Codex** has stopped the full
containment scope and reaped the provider. After a clean Finish, **Resume native** can reopen the exact saved thread and
private profile while the current app runtime retains its provenance. It does
not promise recovery after restarting the app; see the Agent Workspace guide.
The native response, command, and file cards keep the current/latest turn plus
an oldest-evicting, byte-budgeted history of compact completed-turn summaries.
Each history entry retains its Ember-local turn identity; follow-up turns also
retain the reviewed feedback that caused them, while approval authority remains
confined to the active turn. This is a bounded review aid rather than a durable
transcript; the Git diff remains cumulative from the task's immutable base commit.

**Start Claude retains Claude's permission checks; denied tools require interactive Terminal handling. Start Kimi uses automatic tool permission.** Kimi can run tools automatically with your user account's file access; Claude
runs permitted tools and reports denied operations for interactive recovery. Their separate Git worktree is not a security
sandbox and does not restrict file access to that directory. The task card
shows this warning beside the start actions. Neither mode has Codex-style
private-home or cgroup containment. **Terminal fallback** delegates interactive
prompts to the provider CLI; it does not add filesystem isolation.

Native Codex runs with approval policy `never`, hosted web search and tool
network access disabled, and `/tmp` excluded from tool writable roots. Its
tool-write capability is the descriptor-pinned worktree; the app-server keeps
its own transient state in a separate Ember-owned private directory. Account
default and remote execution environments are explicitly disabled for both
the thread and turn. Provider
transport to the configured Codex service still requires network access. If a
managed Codex policy raises an approval request, Ember retains and shows the
complete exact request but only allows **Deny**. Accepting either command or
file-change approval is deliberately disabled in this first native slice,
because an accepted action cannot yet be bound to Ember's pinned worktree and
process containment. **Open terminal Agent** remains the opaque compatibility fallback
and does not receive saved command/output context. Closing that PTY marks its
task cancelled; a successful child exit becomes **Ready for review** and keeps
the transcript available. Both paths diff against the commit captured when the
worktree was created, so Agent commits stay visible.

Ember stops the complete native cgroup, verifies it is empty, and reaps the
provider before publishing the terminal event that unlocks validation. An
out-of-scope guardian triggers `cgroup.kill` if Ember exits without its normal
shutdown path. Initial redaction covers only the attached command, relative
cwd, and captured terminal output; Codex may separately send worktree content
and tool output according to its provider behavior. Task metadata is currently
runtime-only; **Hide task** only hides that metadata and deliberately leaves the
active worktree untouched. It is unavailable while the Agent, its preparation or
validation is still running. **Hidden (N)** lists hidden tasks; **Restore** returns
one to the lifecycle state it had when hidden, with its native transcript, and
never starts, validates or accepts work.

The native path does not load the user's Codex configuration, trust database,
MCP servers, hooks, plugins, apps, or refresh token. Ember creates a private
0700 `CODEX_HOME` with an empty config, passes only the current in-memory
ChatGPT access grant through app-server's login RPC, and attests the effective
config and its source layers before starting a thread. Project or managed
configuration that cannot satisfy that proof fails closed and leaves the
terminal compatibility continuation available. Tool subprocesses receive a
separate no-login environment: only a vetted absolute PATH (including safe
user-owned toolchain directories), the user's HOME, and basic locale/identity
variables; proxy credentials and the provider's private state are not exposed.
Because this relies on experimental app-server APIs, Ember currently gates the
native path to the audited `codex-cli 0.147.0` protocol identity.

The current Codex `workspaceWrite` policy confines writes but does not provide
a general host-file read boundary. Starting native Codex therefore also trusts
the installed Codex sandbox to read files available to it and potentially send
their contents to the configured provider. Ember removes shell-startup hooks,
user D-Bus access, and API-key environment variables from the provider child,
but this is not a substitute for a filesystem-read sandbox.

When an Agent process finishes successfully, **Run validation** executes the
same exact, non-truncated single-line command that created the task. Ember maps
the source repository subdirectory into the isolated worktree, canonicalizes
the target, and rejects missing paths or symbolic-link escapes before starting
a separate read-only-after-exit validation terminal. The task card records each
attempt as running, passed, failed, needs review (no authoritative exit
status), or cancelled. A failed validation does not masquerade as an Agent
runtime failure, and a passing validation still requires the explicit **Mark
complete** action after diff review. Validation cannot start until a native
Agent event stream has fully ended. A native task may run sequential turns only
while its original loaded session remains alive; after that session stops, the
terminal compatibility path is the explicit continuation after an unsuccessful
native session. If a later turn fails after an earlier review point, Ember
preserves that reviewable diff and offers either validation or explicit terminal
recovery after the provider is fully stopped. A direct Agent terminal or native terminal fallback that exits
unsuccessfully can be retried in the same isolated worktree; the old transcript
binding remains authoritative until a new PTY has spawned and atomically takes
its place, without changing runtime provenance or reopening native one-shot
authority. The validation shell uses non-login command mode so a login profile
cannot silently move execution out of the checked worktree directory. Ember
reuses the source terminal's captured shell identity, disables supported-shell
startup files, verifies that Git still registers the exact task worktree and
branch, then carries the verified cwd into the child through an open directory
descriptor and `fchdir` rather than resolving the path again.

The Settings panel exposes the same clipboard and paste-confirmation policies
under **Advanced → Security**, including a way to re-enable confirmation after
choosing “Don't ask again” in the paste preview.

`session_history_file` may point at a custom session snapshot location. Other
state is stored beside the config:

- `session_history.json` — tabs, names and working directories
- `ui_history.json` — recent commands and search history
- `keybindings.toml` — user binding overrides
- `themes/*.toml` — custom themes

Ember checks `ui_history.json` against the version loaded or last saved by
this window. If a second window changes the file, a conflicting save preserves
the disk copy and pauses palette and Find history saves in the stale window.
To resume saving without a restart, open the command palette with
`Ctrl+Shift+P` and choose **Reload UI History** (重载界面历史). You can also
bind `history:reload_ui` in `keybindings.toml`.

Reload replaces this window's unsaved palette and Find history with the lists
on disk. It keeps the current Find query and leaves shell command history
(`Ctrl+Shift+H`) alone. A missing file loads empty lists. If Ember cannot read
or validate the file, it keeps both lists in memory and leaves saving paused.
Repair or move the file before reloading again.

Only the first running ember instance owns and updates the shared session
snapshot, preventing a secondary window from overwriting the primary state.
Restore is capped at 64 sessions and 4 MiB of snapshot data. Malformed or
oversized snapshots are moved to a timestamped `.corrupt-*` backup before a
fresh session is saved; if that backup cannot be created, persistence remains
disabled for the run instead of overwriting the original. The writer applies
the same bounds, tab names are shortened on a UTF-8 boundary, and a saved
working directory that no longer exists falls back to the default directory.

### Command correction

Off by default: it needs both `ai_enabled` and `command_correction_enabled`
(**Settings → AI & Agent → Offer corrections for failed commands**). With them
on, a failed command that Ember can classify *narrowly* — `command not found`,
an unknown subcommand, an unknown option, an APT package name `apt` could not
locate, or a correction the failed tool printed itself — raises one review card
above the active session. An ordinary nonzero exit raises nothing.

The card is review-first, and nothing on it runs by itself. It pre-fills an
editable field with the proposal, takes keyboard focus only from a clean, idle
prompt and only within a bounded retry window, and its first frame cannot
consume a trailing Enter from the same input batch as approval. The primary
action reads **Insert for review** — the command is written to the prompt and
the user presses Enter — unless the proposal was verified against this host, is
still exactly as proposed, and is not destructive; only then does it read **Run
verified command**. Any edit downgrades it back to insert-only on the same
frame. A destructive draft (`rm -rf …` and friends) is now labelled
`⚠ destructive` beside the field; it was always offered, but previously in the
same chrome as `git status`. Escape, **Dismiss** and the window ✕ close the card
and cancel the request behind it.

**Verified locally, or suggested by a model.** Two evidence classes reach the
card and it says which:

- *Verified* — the replacement exists in this host's APT package index or on its
  executable PATH. Nothing leaves the machine, and this is the only class that
  can offer direct execution.
- *Unverified* — a correction the failed target printed, or the AI fallback.
  These are always insert-only.

The AI fallback runs only when `ai_share_command_context = true` (or the
provider is a directly configured loopback Ollama endpoint, with no inherited
HTTP proxy), because its payload is exactly the failed command, the working
directory and a bounded sample of that command's output. With the switch off —
its default — no AI correction is requested and none appears, while the
locally verified ones keep working. Ember has gated the fallback this way since
the feature landed; as of 2026-08-29 all four jterm terminals do, which is what
the shared engine's `ContextSharing` state now enforces at compile time.

**What a proposal may not be.** A candidate is refused, not shown, when it adds
shell control syntax the original did not have, adds `sudo`/`doas`/`su`, adds
`ssh`/`mosh`/`scp`/`sftp`, is unchanged, is not one printable line, exceeds
16 KiB, or — new on 2026-08-29 — hands a pipeline stage to a shell or
interpreter the original did not. That last rule is the reason a failed
`curl … | head -20` can no longer be "corrected" into `curl … | sh`: the older
check only asked whether a `|` was *present*, and the original already had one.
The rule compares the set of interpreters each pipeline stage runs, so `|  sh`,
`| /bin/sh`, `| zsh`, `| busybox sh` and `| xargs -n1 sh -c` are all refused,
while `ls | gerp foo` → `ls | grep foo` is still offered.

**Automatic helpers.** Gathering evidence runs two programs for you, without
asking: `bash --noprofile --norc -lc 'compgen -c | LC_ALL=C sort -u'` to
enumerate command names, and `apt-cache pkgnames` to check a package name.
Those are the only two programs this surface may ever execute. Both are
resolved through the family's shared trust predicate, which also checks every
directory on the way to them: a binary that is group- or world-writable, or
owned by neither root nor you, is not a system helper, wherever on `PATH` it
sits. On a host where neither passes that check, PATH-verified corrections
still work — command names then come from a read-only directory walk of the
same `PATH`, which executes nothing — but APT-verified package corrections
disappear, because nothing else can answer that question. That is the intended
trade: the alternative was executing the binary. Running Ember as root no
longer disables every helper (see **Security notes**).

**Untrusted completions raise no card.** A command block whose end Ember had to
infer — a later prompt forced it shut and the OSC 133 end mark never arrived —
carries stale scrollback and a guessed status, so it is now skipped here, as it
already was by the execution journal, the Agent panel and the long-command
toast. Cards that used to appear after an interrupted or force-closed block will
stop appearing.

Since 2026-08-29 the whole engine half of this feature — classification, token
extraction, ranking, the safety gate, the prompt, the reply parser, the helper
trust predicate, the probe layer and the request epoch machine — lives in
`jterm_core::command_correction` and is shared verbatim with anvil, forge and
frost. Ember keeps only the card, its focus and arming rules, and the effect the
app applies to the PTY.

### Workflows

A workflow is a saved command template with named parameters — the jterm
family's shared "parameterised snippet" format. `Ctrl+Shift+M` opens the
picker; fuzzy search matches name, description and tags. Enter on a result
opens the parameter dialog, or — for a template that declares no arguments —
goes straight to the prompt. **Insert command** (or Enter in the dialog) writes
the rendered command to the prompt and stops. Nothing is executed for you, the
same review-first rule the correction card and the history picker follow, and
insertion takes the identical guarded path: a read-only task terminal, an
alternate screen, a prompt that is not ready or not empty, or pending input all
refuse it. Escape closes either surface. The library is re-read each time the
picker opens, so a file added on disk appears the next time you press
`Ctrl+Shift+M`.

Press `Ctrl+Enter` on a template without parameters to copy its full command
to the clipboard. For a template with parameters, this opens the form for
review, even if every field has a default. Edit the values and choose
**Copy** or press `Ctrl+Enter` again. Ember validates the full command
even when the preview is shortened. Copy leaves the terminal untouched.
If validation or copying fails, the form keeps your edits for another try.

Browse up to 1,024 loaded workflows in pages of 15. Choose **Prev** or
**Next**, or press `Alt+PageUp` or `Alt+PageDown`. Use `Alt+Home` and
`Alt+End` to jump to the first and last match across all pages. The arrow
keys and plain `PageUp` and `PageDown` navigate within the current page.
Changing the search starts on the first page. Press `Enter` after the new
page appears to select a workflow.

Use `tag:git args:yes` to find the bundled Git templates with parameters.
Try `tag:git,net` for either tag or `tag:git tag:branch` for both. Add
search words before or after the filters. For example, `tag:git rebase`
ranks the interactive rebase template first among the bundled Git results.
Chinese filters work too, as in `标签：git、net 参数：有`.

`args:no` matches templates without parameters. An argument with a default
still counts as a parameter. `shell:bash,zsh` or `解释器：bash，zsh` matches
only templates that explicitly declare one of those shells. The filter
doesn't change which shell receives the command. Shell names match whole
values and ignore ASCII case.

Quote a workflow tag containing spaces or commas, as in `tag:"release notes"`
or `标签：“QA, EU”`. For example, `tag:"QA, EU",ops -tag:"local only"`
accepts either `QA, EU` or `ops` and excludes `local only`. Tags match
whole values. If the tag itself includes quotation marks, surround it with
a different pair. For example, `-tag:"「生产」"` excludes the literal tag
`「生产」`. The picker lowercases tags and recognizes composed and
decomposed accents. An unfinished quote keeps the picker open and disables
confirmation and copying until corrected.

Use `args:required` to find a template with at least one parameter that
has no default. Use `args:optional` to find templates with parameters that
all have defaults. The picker shows how many parameters require input.
Hover over a result to see the parameter names. An asterisk marks a
required value.

Search by exact, case-sensitive parameter name with `arg:target`. Try
`arg:target args:optional` for the bundled interactive rebase template or
`参数名：container 参数：必填` for the Docker log template. A comma list
such as `arg:target,container` accepts either name. Repeat the filter to
require both. Use `-arg:target`, `-tag:demo` or `-shell:zsh` to exclude
matches. For example, `tag:git -arg:target` finds the bundled feature
branch template.

The picker fits narrow windows and preserves your reading position when you
scroll. Parameter forms keep their actions visible while long templates and
up to 64 fields scroll. Tab and Shift+Tab stay within the workflow dialog.
Pressing Enter on **Reset** restores that field's default and keeps the form
open. Enter on **Cancel** closes the dialog without filling the prompt.
Validation feedback stays beside the actions, and a refused Enter keeps the
current field ready for correction. Typing reveals an offscreen focused field.

The live preview keeps missing parameters visible as placeholders. It shows
up to 4 KiB of escaped text and marks a shortened preview with an ellipsis.
Expansion is limited to 64 KiB, even while you are filling in the form.
An argument over 64 KiB stays in its field for correction and blocks insertion.
**Insert command** validates the full command using the original field values.

Workflow files are TOML or YAML (`.toml`, `.yaml`, `.yml`) and are read, in
precedence order, from:

1. `~/.config/ember/workflows/`
2. every entry of `$EMBER_WORKFLOW_DIR` — a `:`-separated list that *adds* to
   the standard locations rather than replacing them
3. `~/.local/share/ember/workflows/`
4. `<dir>/ember/workflows/` for each `$XDG_DATA_DIRS` entry
5. the checked-out `scripts/workflows/` when Ember runs from a source tree

Workflow *names* are unique across the whole path and the first occurrence
wins, so a file in `~/.config/ember/workflows` shadows an installed example of
the same name. The picker lists the library alphabetically by name. A file that
does not parse is skipped without hiding the rest; Ember logs its path and
reason and shows a bounded one-line toast naming the first rejected file. The
toast repeats only when the set of rejected paths changes, so reopening the
picker does not nag while fixing or newly breaking a file remains visible. Each
file is opened with `O_NOFOLLOW` and read under a size cap, so a symlinked or
oversized workflow file is refused rather than followed.

```yaml
name: "Kill process on port"
description: "Find and kill whatever is listening on a TCP port"
command: "lsof -ti tcp:{{port}} | xargs -r kill -{{signal}}"
tags: [net, debug]
args:
  - name: port
    description: "TCP port"
    default: "3000"
  - name: signal
    description: "Signal to send (TERM/KILL/HUP)"
    default: "TERM"
```

`{name}` and `{{name}}` both substitute a declared argument, and placeholder
names are trimmed, so `{{ port }}` binds exactly like `{{port}}`. A `{{…}}`
that matches no argument is the literal-brace escape and emits single braces,
mirroring `format!` — `awk '{{print $1}}'` renders `awk '{print $1}'`.

**An argument that declares no `default` can no longer be left blank** (changed
2026-08-29). Ember used to pre-fill every parameter field with the empty
string, so `kill -9 {{pid}}` submitted with an untouched **Pid** field rendered
`kill -9 ` and put *that* at the prompt. Submitting it now reports
`missing values: pid`, the dialog stays open with the error, and the row is
marked `*` — with `* needs a value` in the dialog footer — before Enter is ever
pressed. Whitespace-only counts as blank.

Declaring a default is how a file says that an empty value is meaningful there.
`default: ""` still renders empty, and clearing a field that *has* a default is
a deliberate empty value rather than a fallback to the default. The one bundled
example this changes is `docker-tail-logs.yaml`: its `container` argument
declared `default: ""` while plainly meaning "required", which would have
inserted `docker logs -f --tail 100 `. That empty default is gone, so
`container` must now be filled.

Two further changes in the same direction:

- A declared argument name with leading or trailing whitespace (`name: "pid "`)
  is now rejected at load. It used to load clean and then bind nothing:
  `{{ pid }}` rendered as the literal `{ pid }`, the dialog considered the form
  complete, and whatever was typed in that field was dropped on the way to the
  prompt.
- `{{` and `}}` now nest, so an unterminated `{{` survives a later placeholder
  closing a pair. `awk '{{print $1}' {{log}} | sort -u` used to render as
  `awk '{print $1}' access.log | sort -u` — a different, executable awk program
  — because the scan for the closing braces ran to the end of the template.
  Nested JSON bodies such as `-d '{{"a":{{"b":1}}}}'` are unaffected.

Since 2026-08-29 discovery, the bounded reader, both parsers, validation and
the template engine live in `jterm_core::workflows` and are shared verbatim
with anvil, forge and frost — the four terminals read the same files out of the
same directories, so a difference in what one of them accepted was a difference
in what a user's file *meant* depending on which terminal opened it. Ember
keeps its search-path policy, its alphabetical load order and the egui overlay.

### Keybindings

Defaults include:

| Action | Binding |
| --- | --- |
| New session | `Ctrl+Shift+T` |
| Close focused pane and its session | `Ctrl+Shift+W` |
| Next / previous tab | `Ctrl+Tab` / `Ctrl+Shift+Tab` (`Ctrl+PageDown` / `Ctrl+PageUp`) |
| Tabs 1–8 / last tab | `Ctrl+1`…`Ctrl+8` / `Ctrl+9` |
| Switch to last used tab | `Ctrl+Alt+P` |
| Last active session | `Ctrl+\`` |
| Copy / paste | `Ctrl+Shift+C` / `Ctrl+Shift+V` |
| Search | `Ctrl+Shift+F` |
| Recall a command from history | `Ctrl+Shift+H` |
| Switch to an open tab by title, state or pane count | `Ctrl+Shift+L` |
| Find and replace selection | `Ctrl+Alt+R` |
| Command palette | `Ctrl+Shift+P` |
| Quick Select to copy a path, URL, address, hash or UUID | `Ctrl+Shift+Space` |
| Copy filtered paths or file names in Quick Select | `Ctrl+Shift+Enter` or `Alt+N` |
| Copy filtered paths as POSIX shell arguments | `Alt+A` |
| Settings | `Ctrl+Shift+O` |
| Toggle sidebar | `Ctrl+\` |
| Left/right / top/bottom split | `Ctrl+Shift+E` / `Ctrl+Shift+D` |
| Focus pane by direction | `Ctrl+Alt+Arrow` |
| Resize pane divider | `Ctrl+Alt+Shift+Arrow` |
| Zoom / restore focused pane | `Ctrl+Shift+Enter` / `Ctrl+Shift+Z` |
| Equalize all pane dividers | Command palette: “Equalize Panes” |
| Main-content font increase / decrease / reset | `Ctrl+=` / `Ctrl+-` / `Ctrl+0` |
| Font size for the group under the pointer | `Ctrl+mousewheel` |
| Window opacity increase / decrease | `Ctrl+Alt+=` / `Ctrl+Alt+-` |
| Select all completed command blocks | `Ctrl+Shift+A` |
| Reinput selected block commands (without running) | `Ctrl+Shift+I` |
| Select previous / next command block | `Ctrl+Shift+[` / `Ctrl+Shift+]` (also bound as `{` / `}`, since layouts report the shifted bracket either way) |
| Jump to the oldest failed block | `Ctrl+Shift+X` |
| Previous / next failed block | `Ctrl+Shift+,` / `Ctrl+Shift+.` |
| Toggle bookmark on the active completed block (or selected Block Search hit) | `Ctrl+Shift+B` |
| Previous / next bookmarked block (wrapping) | `Ctrl+,` / `Ctrl+.` |
| Toggle active selected block output | Command palette: “Toggle Selected Block Collapse”; bindable as `block:toggle_collapse` |
| Collapse / expand all selected block outputs | Review / Actions / command palette; bindable as `block:collapse_selected` / `block:expand_selected` |
| Search/filter completed command blocks | `Ctrl+Shift+G` |
| Toggle Agent panel (per-command approval) | `Ctrl+Alt+G` |
| Toggle AI chats library (read-only; nothing runs) | `Ctrl+Shift+Alt+A` |
| Agent Sessions library | `Ctrl+Shift+Alt+G` |
| Toggle agent Tasks panel (experimental dashboard) | `Ctrl+Alt+Shift+T` |
| Workflow picker (parameterised command templates) | `Ctrl+Shift+M` |
| Help | `Ctrl+Shift+/` |
| Debug overlay | `F12` |

In Find (`Ctrl+Shift+F`), turn on **Word** to match a standalone term.
For example, `port` matches `port=8080` and skips `airport` and `port_id`.
The filter checks the characters outside the match, so it also works with
punctuation in terms like `C++` and `--help`. Combine it with **Aa** for
case sensitivity or `.*` for regular expressions. Use Up and Down in the
query field to recall a query with its options or return to your draft.

With the query field focused, press `Alt+Home` or `Alt+End` to jump to the
first or last collected match. `Alt+PageDown` skips to the first match on
the next matching row. `Alt+PageUp` goes to the last match on the previous
matching row. Both wrap around. Use `Enter` and `Shift+Enter` for individual
matches. When several hits share a row, the row counter shows your position
among them. A **+** on the overall count means the scan hit a limit.
Custom bindings take precedence over the Alt shortcuts. The corresponding
buttons are still available.

The Find bar moves below a hit near the top of the window and above a
hit near the bottom. It stays put while you move between matches in the
middle. In a split workspace, only the focused pane controls its position.

With two or more results, press `Alt+G` in the query field or click
**Go to…**. Enter a match number and press `Enter` or click **Go**.
Numbers start at 1 and cover only the collected matches. ASCII and
full-width digits work. Press `Esc` to return to the query without jumping.

Copy directly from the Find field while keeping your terminal selection
and prompt draft.

| Shortcut | Button | Clipboard contents |
| --- | --- | --- |
| `Ctrl+Y` | **Copy hit** | The original match, with its case and complete graphemes |
| `Ctrl+Shift+Y` | **Copy row** | The matching physical row, without joining wrapped neighbors |
| `Ctrl+Alt+Y` | **Copy all rows** | Each matching physical row once, including rows with identical text |
| `Ctrl+Alt+Shift+Y` | **Copy all hits** | Every match, including repeated and overlapping literal matches |

A case-insensitive search for `warn` on a row containing `Warn` and `WARN`
copies two entries with **Copy all hits** or one row with **Copy all rows**.
Batches use terminal order and separate entries with LF, with no trailing LF.

A partial scan, 20,000 hits or a batch over 1 MiB leaves the clipboard
unchanged. You can still copy a safe hit or row individually. Edit a filtered
or shortened query before copying. Stale results and unsafe text never
replace the clipboard.

Custom bindings take precedence. When a query edit can be redone, `Ctrl+Y`
redoes it. Use **Copy hit** to copy in that case. Finish or cancel an IME
composition first.

Find matches within a single terminal row. **Word** checks the neighboring
characters across soft wraps, so wrapping `port_id` after `port` still
excludes it. The selected result follows its row when nearby lines move.
If the row is deleted or the terminal switches screens, use Next or Previous
to pick a fresh result. With native grapheme handling on,
Find searches the original text in live rows and scrollback. Matching part of a
combined character highlights the whole cell, including both columns of a wide
glyph. Command output capture, Block Search and saved screen snapshots also
keep the original text, including when a full-screen program clears the screen.
Input checks for invisible formatting characters still apply.

Press `Ctrl+Shift+H` to browse the most recent 2,000 available shell commands.

历史查询可用 `within:24h older:1h`，或 `近：24小时 早于：1小时`，将记录限定在打开选择器前 1 至 24 小时内。时间以选择器打开时为基准，刷新和翻页保持同一基准。相同条件取交集，缺少结束时间和未来时间不会匹配；无效条件会暂停回填及复制。

按 `Alt+D` 或点击 **Copy directory**（紧凑窗口中为 **Copy dir**），复制选中历史记录的原始工作目录。缺少或不安全的目录不会覆盖剪贴板，私密、已分离或切换后的来源会被拒绝。复制后历史选择器保持打开。
Page Up / Page Down 按当前可见高度和实际行高移动，Alt+Page Up / Page Down 仍切换结果页。

Type part of a command or working directory to narrow the list. Toggle **Failed**
with `F2` to see only commands with a nonzero exit status. Toggle **Unique**
with `F3` to keep the latest matching run of each command per working
directory. Turn on both to find the last failure even if a later run
succeeded.

Press `F5` to reload the history file while keeping the query and filters.
`F6` turns on **Frequent** and **Unique** together. Each group shows the
latest matching run and counts matching runs in the loaded history window.
Groups with the most runs come first, with ties resolved by search score
and then recency. Press `F6` again to keep grouping without ranking by
frequency. Turning off **Unique** restores individual runs.

Start a query with `runs:3` for exactly three runs per command and directory,
`runs:2-5` for an inclusive range, or `runs:3+` for at least three. Use
`-runs:1` to exclude one-off commands. Counts range from 1 to 2,000 and
reflect the other filters in the loaded history window. For example,
`under:/work within:7d exit:1 runs:3+ git` finds Git commands that returned
status 1 at least three times in the same directory during the last week.
All matching runs are shown until you enable **Unique** or **Frequent**.

Press `F7` to show commands that both succeeded and failed in the same
directory. **Mixed** enables grouping and keeps **Frequent** if already on.
Each group shows success and failure counts alongside its latest result.
Press `F7` again to clear **Mixed** while keeping groups, or `F3` to see
individual runs. Turn off **Failed** first if you want mixed results,
because `F2` removes successes before the groups are counted.

Use `under:/work/ember runs:3+ outcome:regressed cmd:cargo` to find commands
containing `cargo` with at least three matching runs, an earlier success and
a latest failure.
`outcome:recovered` requires an earlier failure and a latest success.
`outcome:mixed` accepts either case. Use `outcome:success` or
`outcome:failed` for groups with only that result, or `-outcome:mixed` to
exclude mixed groups. All of these filters use only loaded runs matching
the other search conditions. A typed outcome filter preserves the current
grouping and sort order.

Start a history search with `exit:0` for successes or `exit:1,126-130 git`
to find Git commands with status 1 or 126 through 130. Use `-exit:0` to
exclude successes. Chinese filters such as `退出码：1，127` also work.
Separate filters with spaces to require all of them. These filters run
before **Unique**, so a newer success cannot hide a matching failure.
After the first ordinary search word, `exit:` is literal search text.
An incomplete or reversed range blocks copying and filling the prompt.

Use `within:30m` for commands that finished in the last 30 minutes, or
`older:7d` for commands that finished more than seven days ago.
For example, `within:7d older:24h exit:1 git` finds failed Git commands
with status 1 between one and seven days old. The upper bound is inclusive.
Use positive whole minutes, hours or days. Chinese filters such as
`近：7天 早于：24小时` work too. Put time filters before search words.
The picker measures age when it opens, so results stay stable as you
browse. Time filters exclude entries with missing or future finish times.

Use `cmd:` to search only the command text and `cwd:` to search only the
recorded working directory. Both look for a case-sensitive substring.
For example, `cwd:"/work/My App" cmd:"git log" -cmd:--stat` finds runs
of `git log` in matching directories and excludes commands containing
`--stat`. Entries without a recorded directory can pass a negative
directory filter such as `-cwd:/tmp`.

Put these filters before ordinary search words. You can combine them
with time and exit filters, as in `within:24h exit:1 cmd:cargo test`.
Enclose a value containing spaces in paired quotes. Backslashes stay
literal. Chinese filters such as `目录：「我的项目」 命令：“git log”` work
too. Incomplete quotes block copying and filling until corrected.

Toggle **Folder** with `F4` to show only commands recorded in the directory
the shell reported when you opened the picker. Paths must match exactly,
so commands from subdirectories stay hidden. Hover over **Folder** to see
the path. If the shell hasn't reported a usable directory, the control
is disabled. Filters leave saved history unchanged.

To include subdirectories, start the query with `under:/work/ember`.
This includes `/work/ember/src` and skips `/work/ember-next`. Use
`-under:/work/ember/target` to exclude a subtree. Quote paths containing
spaces, as in `under:"/work/My App"`. Paths must be absolute and contain
no `..` components. The filter compares recorded path components without
accessing the filesystem or resolving symlinks.

- Use **Prev** and **Next** or `Alt+PageUp` and `Alt+PageDown` to move between
  pages of 15 results. Jump to the first or last match with `Alt+Home` or
  `Alt+End`. Changing the query or filter returns to the first page.
- Within a page, use the arrow keys or `PageUp` and `PageDown` to select a row.
  Click a row or press `Enter` to fill the prompt for review. The command
  stays unexecuted until you submit it in the shell. Press `Esc` to cancel.
- Press `Ctrl+Enter` to copy the full highlighted command, even when the
  row shows an ellipsis. The shell prompt stays unchanged. If copying
  fails, the picker stays open for another attempt.

Select text and press `Ctrl+Alt+R` to replace text in a copy of the selection.
Turn on **Word** to match a whole term such as `--help` or `C++` without
matching it inside a longer word. Leave the replacement empty to delete
matches. Choose **Preview** to see the replacement count and compare
**Before** and **After** at the first actual change. Each sample shows up
to 256 Unicode characters. Ellipses outside the quotes mark omitted text.
Tabs and line endings appear as escapes. An unchanged result appears once.

The preview reports the first actual change by line and column, starting
at 1. A line feed starts a new line. Each Unicode scalar counts as one
column, even for wide characters. The byte counts show the UTF-8 sizes of
the entire selection and result, including text outside the samples.

With **Regex** on, enable **Line anchors** to match `^` and `$` on each
line. For example, use `^INFO ` to replace a prefix on multiple lines.
This leaves the meaning of `.` unchanged. By default `$1` inserts the first
capture group. Enable **Literal $** to keep text such as `$HOME`, `$1`
or `$$` exactly as typed in the replacement.

Preview leaves the clipboard and terminal untouched. If the selected text
changes, preview it again before copying or typing, including after a failed
copy or canceled paste. Copy and Type accept a result of up to 256 KiB. If
it is larger, the panel keeps the selection and both fields so you can
refine the query.

Open the command palette with `Ctrl+Shift+P` and type `查找文本` (Find),
`查找替换` (Find and Replace), `跨块搜索` (cross-block search), `命令历史`
(command history), `工作流` (workflows) or `快速提取` (Quick Select). Press
`Enter` to run the highlighted command. Use `左右分屏` for side-by-side
panes and `上下分屏` for stacked panes. Complete phrases
also match with spaces, including full-width spaces as in `左右　分屏`.

Click a category or start with `cat:terminal split` to narrow the list.
Use **All** to remove the category while keeping the search text. The six
categories are `session`, `edit`, `search`, `terminal`, `window` and `config`.
Combine one category with an ID filter such as `cat:terminal id:block:`.
Chinese queries such as `分类：终端 分屏` also work.

You can also find a command by its ID from `keybindings.toml`. Enter
`block:toggle_collapse` for that exact palette action. Use `id:block:`
to browse the block commands, or `标识：focus_` to find IDs containing
`focus_`. The filter ignores case and ranks exact matches first. An empty
or unmatched ID filter leaves the list empty.

Hover over a command to see its ID, even when the row shows a shortcut.
Press `Ctrl+Enter` to copy the highlighted ID for use in `keybindings.toml`.
This leaves the command unexecuted and the recent commands list unchanged.
If copying fails, the palette stays open so you can retry.

In the command palette, Quick Select and Find & Replace, finish or edit
any active input method composition before using a result. Changing
focus alone can leave draft text in the field. The controls stay
unavailable until the draft is committed, canceled or edited.

Use `Ctrl+Shift+L` or **Switch Tab** to search open tabs by displayed title.
For example, `panes:2+ -is:active` lists other tabs with at least two panes.
Use `is:pinned`, `is:marked`, `is:split` and `is:private` to narrow the list.
Use `title:is:split` to find those literal words. Press Enter to restore the
target tab's focused pane, or Esc to cancel. The command ID is `session:switcher`.
Lowercase queries also match non-ASCII titles. Try `öfn` for `Öffnen` or
`title:проект` for `ПРОЕКТ`.
When several tabs have the same title, press Tab to focus each result in
turn and Enter to open the focused tab. If the list changes while you
confirm, check the results and press Enter again.
If you bind Switch Tab to a Ctrl+Alt shortcut, an AltGr character delivered
with that key stays in the active editor or terminal.

Switch Tab, Quick Select and fuzzy command history searches recognize
both spellings of `Café`, whether the last letter is a single `é` or an `e`
followed by a combining acute accent. Accents still matter. For example,
`dir:Café` matches both spellings in Quick Select. Copying a path keeps its
original spelling. Exact history filters and grouping still distinguish the
original records.

In Switch Tab and fuzzy history searches, an uppercase letter anywhere
in the search term makes the entire fuzzy match case-sensitive. In Switch
Tab, `Éd` finds `Édit work` and skips `ÉDIT`. A whole title that differs only
in case still takes priority. History searches match against the command
and its working directory together.

Press `Ctrl+Shift+Space` to open **Quick Select**. You can also press
`Ctrl+Shift+P`, search for `Quick Select` and press `Enter`. The picker freezes
matches from this pane when it opens. Filter by text or type, e.g. `path`,
`url`, `address`, `hash` or `uuid`. Use ↑/↓ or Page Up/Down, then `Enter`
to copy. `Alt+1` through `Alt+9` copy the corresponding filtered item.
`Ctrl+Enter` copies all matches once each, one per line. `Shift+Enter` copies
all matches as a JSON array. `Esc` cancels.

Page Up and Page Down use the displayed result height, including wrapped rows.

Press `Alt+D` or choose **Copy directories** in the Files menu to copy distinct explicit parent folders from the filtered paths. Roots, drive letters and original spelling are preserved. A sibling filename without a directory contributes no parent. Custom `Alt+D` bindings take precedence.

Choose **Files** or, in a small window, **Copy** to export paths from the
filtered list. `Ctrl+Shift+Enter` copies paths without line or column numbers.
`Alt+N` copies just the file names. Both skip other types, preserve spelling
and keep the first occurrence of each value, one per line. For example,
`src/main.rs:8:2` and `tests/main.rs#L9` yield two paths and one file name,
`main.rs`. Marks do not change these exports. Hidden results stay excluded.

Press `Alt+A` or choose **Args** in the same menu to copy the filtered paths
as space-separated POSIX shell arguments. This uses the same distinct paths
as **Copy paths**, independent of marks. Each argument is quoted separately.
Nothing is inserted or executed. For paths beginning with `-`, add `--` before
the arguments if the target command supports it. The menu remains available
if you have assigned `Alt+A` to another action.

These shortcuts work with the filter focused. The default `Ctrl+Shift+Enter`
still zooms a pane outside Quick Select. If you have assigned another action
to either shortcut, use the menu. After copying, release the main key before
typing it again. Its repeats stay out of the terminal even if you lift the
modifiers first.

To copy a subset, tick the boxes beside the values or press `Alt+M` on each
highlighted row. Clicking the value itself still copies that one item.
`Alt+Enter` or **Copy marked** copies the visible marked items in display
order, one per line. **Marked JSON** copies the same subset as a JSON array.
These mark and copy shortcuts work with focus in the filter and yield to
custom bindings.

To select a range, mark the first row with `Alt+M`, move to the last row and
press `Alt+Shift+M`. You can also click the first checkbox and Shift-click
the last checkbox. Both endpoints are included, in either direction.
Unchecking the first box lets you clear a range the same way. The outlined
checkbox stays the starting point until you toggle another single item,
edit the filter or use a bulk selection button. With no starting point, a
range gesture toggles just that item and sets it as the start.

For example, mark paths and links, then filter by `type:url`. Clearing the
filter brings the marked paths back. Keep the filter and choose **Marked JSON**
to copy just the marked links. A successful copy closes the picker. **Mark all**
adds every filtered result to the selection. **Invert** switches each
visible checkbox. **Clear visible** removes marks from the filtered results.
Only **Clear all** removes hidden marks too. At narrower widths, look under
**More** or use the **Marks** and **Copy** menus. A count such as `1/3`
means one of three marked values is visible.
If the clipboard write fails, the picker stays open for another try.
With no visible marks, copying the subset leaves the clipboard unchanged.

Use space-separated keywords in any order. For example, `type:path src .rs`
matches only paths containing both `src` and `.rs`. Line anchors such as
`lib.rs#L7-L9` and visible `sandbox:/mnt/data/…` paths are copied as displayed.
Use `type:path,url src` or `类型：路径，网址 src` to find paths and URLs containing
`src`. Prefix a type list with `-` to exclude it, e.g. `-type:address,hash`.
Chinese labels are `路径`, `网址` (or `链接`), `地址`, `哈希` and `标识符` (UUID).
Use `,`, `，` or `、` without spaces inside a list. Separate terms must all
match. An empty or unknown type displays `Invalid type` and disables copying.

Use `scheme:https,ssh` or `协议：https、ssh` to filter URLs by protocol.
For example, `scheme:https host:*.example.com port:8443` finds HTTPS
links to subdomains on that explicit port. Only the outer URL counts.
The supported schemes are `http`, `https`, `ws`, `wss`, `ssh`, `git`,
`git+ssh`, `ftp`, `sftp` and `file`. An exclusion such as `-scheme:file`
keeps ordinary paths and other non-URL items. Empty or unknown scheme
names disable copying until corrected.

Use `host:example.com` or `主机：example.com` to match the host of a URL
or address. `host:*.example.com` matches subdomains at any depth. Include
the root domain with `host:example.com,*.example.com`. To exclude a specific
endpoint, try `-host:localhost:3000` or `-host:[::1]:3000`. A port filter
matches only an explicit port. Host matching ignores usernames, paths,
queries and fragments, and performs no network lookups. Invalid host
filters disable copying until corrected.

For `https://परीक्षा.भारत:8443/doc.हिन्दी`, try `host:परीक्षा.भारत`,
`port:8443` or `ext:हिन्दी`. Combining marks must follow a base character.
On Linux, Ember includes Noto Sans Devanagari, Noto Sans Bengali and
Noto Sans Thai in the fallback list when those families are installed.

Use `port:443,8000-8090` to find URLs and addresses with port 443 or any
port from 8000 through 8090. Add `-端口：8080` to exclude port 8080.
Only explicit ports count, so `https://example.com` has no port to match.
Port numbers run from 0 to 65535. Empty entries, reversed ranges and
out-of-range values disable copying, including in exclusions.

A bare name like `api.example.com:443` looks like a file and line number.
Quick Select keeps it in the Path category so file filters still work.
Use `host:*.example.com port:443` to include it in a port search. A port
filter alone skips file locations such as `File.rs:42`.

Use `source:grid` or `来源：屏幕` for the displayed grid and `source:history`
or `来源：历史` for items from completed command output. If a value occurs
in both, the grid copy wins. For example, `source:history ext:rs line:8`
finds Rust locations covering line 8 in older output. Use `-source:history`
to exclude older output. An empty or unknown source disables copying.

A displayed path such as `“./monthly report.pdf”` stays in one piece. Use
`type:path "monthly report"` to match that sequence, including the space.
Quoted phrases search only the value you would copy, ignoring case. Use
double quotes, `“”`, `「」` or `『』` and separate terms with spaces. Empty or
unfinished phrases display `Invalid phrase` and disable copying.

命令面板和 Quick Select 会根据当前列表的可见高度和实际换行位置处理 `Page Up`、`Page Down`。窗口或字号变化后，下一次布局会重新计算翻页距离。

用 `has:space` 或 `有：空格` 找出含空格的路径，用 `has:absolute` 或 `有：绝对路径` 匹配以 `/` 开头的路径、带根目录的 Windows 盘符路径和 UNC 路径。它们只检查提取到的拼写，不展开 `~`，也不访问文件。条件可组合或用减号排除。例如 `has:absolute has:space ext:rs` 只看绝对路径中带空格的 Rust 文件。

在 Quick Select 中用 `has:line` 查找带有效行号的位置，`has:column` 进一步要求列号，`has:parent` 只保留有明确父目录的文件路径。可用 `tree:src has:line -has:column` 提取源码树中只有行号的记录，也可写成 `目录树：src 有：行号 -有：列号`。网址的端口不算行号，查询词本身可用双引号包住进行字面匹配。

Quick Select 支持按完整目录筛选。用 `parent:src` 只看直接位于 `src` 的文件，用 `tree:src -tree:src/build ext:rs` 检索整棵子树并排除构建目录。也可输入 `目录树：“项目 甲” -父目录：“项目 甲”` 只看下级目录。匹配忽略大小写，保留 `src`、`./src`、`/src` 的区别，不访问磁盘，不改写复制内容。

例如，终端中出现 `./Café\ 新\ 图/main.rs:7:2` 时，可用 `parent:"./Café 新 图"` 筛选。也可以把复制到的目录原样粘贴到引号里，写成 `父目录：「./Café\ 新\ 图」`。`-tree:"./Café 新 图"` 会连同子目录一起排除。复制结果仍保留原有的反斜杠和行列号。相对路径中，反斜杠紧接空格按 Unix 转义处理。若 Windows 目录名以空格开头，请使用带盘符的绝对路径或 UNC 路径。

Use `ext:rs,md` or `后缀：rs、md` to filter paths and URLs by filename.
For example, `type:path ext:rs -ext:test.rs` excludes files ending in
`.test.rs`. An initial dot is optional. Compound extensions such as `tar.gz`
work, and `.env` alone has no extension. The filter skips source locations
and URL queries and fragments. Copying keeps the original text intact.
You can also use `扩展名` for `ext`. Empty list entries and wildcards such
as `*.rs` disable copying until corrected.

Use `dir:src -dir:vendor ext:rs` to find Rust files under a directory named
`src` and exclude those under `vendor`. Each `dir:` matches one complete
directory name anywhere in the path. You can combine several filters in any
order, use `*` within a name or quote spaces as in `目录：“My Project”`.
Only directory names count. A filename, URL host or query containing `src`
does not satisfy `dir:src`. Empty patterns, `?`, path separators and invisible
formatting marks disable copying until corrected, even in exclusions.

For a Unix path such as `./src\ generated/main.rs:8`, both
`parent:"./src generated"` and `parent:"./src\ generated"` find the file.
Use `tree:"./src generated"` to include its subdirectories. In relative paths,
a backslash followed by a space represents an escaped space. Use a drive-rooted
or UNC path for Windows names that start with a space. For a UNC path like `//server/share/src/main.rs`, `dir:share`
and `dir:src` match. The server name is excluded from `dir:` matches.

For compiler output such as `Program.cs(8,3): error`, filter by
`name:program.cs` or `ext:cs` to copy `Program.cs(8,3)` with its coordinates.
A bare filename needs a colon after the position to distinguish it from
an ordinary function call. Drive paths such as `C:/src/Main.cpp(42)` and
UNC paths such as `\\server\share\Main.cpp` also work. At the start of a
diagnostic line, `C:\My Project\Main.cpp(42): error` can contain spaces.
Elsewhere, quote the entire path when it contains spaces.

Quick Select keeps spaces in stack traces. For `File "/work/my app/main.py", line 14`,
use `ext:py line:14` to copy `/work/my app/main.py:14`. For
`at parse (/work/a b.ts:14:2)`, use `line:14 col:2` to copy `/work/a b.ts:14:2`.
It also recognizes Rust source arrows, Java frames, .NET source lines,
Go trace locations and quoted compiler paths. A keycap such as `*️⃣`
in a filename is literal. Only a plain `*` acts as a wildcard.

For a search result such as `src/lib.rs:8:2:let value = 1;`, Quick Select
offers `src/lib.rs:8:2` and scans the rest of the line separately. This
also works with `rg -n` output without a column. The location must start
the line with an unquoted path containing a directory and an extension.
For `net/config.ini:16:192.0.2.7:8080`, use `line:16` to select the file
location or `type:address` to select the address with its port.

Use `line:8` or `行号：8` to find `src/lib.rs:8:2`, `Program.cs(8,3)` and
file links whose anchor spans line 8, such as `README.md#L7-L12`.
Try `ext:rs line:7,12-20 -line:15` to select Rust locations on line 7
or lines 12 through 20 and exclude any span that covers line 15.
Only positive line numbers count. Columns, ports and URL query values
are ignored. Incomplete or reversed ranges disable copying.

Pair `line:8 col:3` to find `Program.cs(8,3)` or `src/lib.rs:8:3`.
`column:2,5-9` and `列号：2、5-9` are equivalent. Use `-列：3` to exclude
column 3. A location with only a line number never matches a positive
column filter. Column numbers start at 1.

For a link ending in `#L7C8-L9C3`, the span starts at column 8 on line 7,
covers line 8 and ends at column 3 on line 9. A search for `line:9 col:4`
therefore skips it. Copying preserves the original link. If a paste is
shortened or contains unsafe formatting, edit the filter before copying.

Press `Shift+Enter` or choose **Copy JSON** to copy all filtered values
as a JSON array of strings in display order. Even a single match keeps
its brackets, for example `["./src/main.rs:7:2"]`. Empty results and
invalid filters leave the clipboard unchanged.

Use `name:main.rs` or `文件名：main.rs` to match the complete filename,
ignoring case. For example, this finds `src/Main.RS:7:2` and keeps the
line and column when you copy it. An asterisk matches zero or more
characters. Try `ext:rs -name:*.test.*` to exclude test files, or
`name:"annual report*.pdf"` for names with spaces. An empty pattern,
unpaired quotes, directory separators or `?` disable copying. To search
for the literal text `name:main.rs`, type `"name:main.rs"`.

Adjacent Markdown links appear as separate entries. For example, when the
terminal displays `[source](./src/file name.rs#L1-L2)`, type `type:path file`,
select the entry and press `Enter` to copy `./src/file name.rs#L1-L2`.
The filter stays local, including queries beginning with `?`. Copying
never runs a command, opens a link or types into the shell.

The snapshot starts with the terminal grid and can include output from
up to 32 recent completed commands. Alternate-screen programs only
contribute their own grid. The picker scans up to 128 KiB and shows at most
128 distinct values, skipping tokens over 2,048 bytes.
The list stays fixed as new text arrives or the window shrinks. Press
`F5` to refresh this pane, keep the filter and select the first match.
Refresh clears old results and marks.
If the pane is temporarily unavailable, press `F5` to retry.

If narrowing the window cuts `tests/smoke.rs:58` down to
`tests/smoke.rs:5`, the next snapshot skips that logical line. A value
that already ended at the new edge stays available, as does complete
command output saved before the resize. When scrolling through history,
bring the whole wrapped line into view to extract its address.

If you see **Skipped clipped lines** or **Clipped**, widen the window,
have the program redraw the output and press `F5`. Widening alone cannot
restore lost characters.

After a program redraws a path containing a flag or emoji in place,
press `F5` to pick up the new line and column numbers. For example, paste
`name:✈️.rs` to find and copy `./✈️.rs:86:9`. Local paths keep the emoji
selector when it changes a pictograph from one cell to two. A stray or
repeated selector, zero-width joiner or bidi control still excludes the
whole path.

If `🇨🇳`, `✈️` or `1️⃣` starts a new row after a soft wrap, copying the
path preserves the whole character and the line number even when the
program writes the character in several parts.

Keycaps match literally. The filter `name:*️⃣.rs` matches only `*️⃣.rs`,
while `name:**️⃣.rs` also matches `a*️⃣.rs`. A plain `name:*.rs` still
matches every filename ending in `.rs`. If the font shows only the base
character, check the result hint for `* keycap (VS16)`.

You can enter a keycap in separate steps. **Incomplete keycap** means
Quick Select is keeping your input while it waits for the last character.
Results stay hidden and copying, marking and refreshing pause. Finish the
keycap to resume filtering. To use the plain star, hash or digit, press
Backspace just after the emoji selector.

A **Limited snapshot** can also mean a line was clipped or had hidden
text. Links are matched by visible text. The picker never copies an
invisible OSC 8 destination in place of its label.
Rebind `edit:quick_select` in `keybindings.toml`.

Block selection is context-sensitive. `Ctrl+Up` starts at the newest block;
once a block is selected, plain `Up` / `Down` collapses and moves the active
edge, while `Shift+Up` / `Shift+Down` expands or contracts the anchored range
and reports the resulting block count. `Enter` reinputs every selected real
command in terminal order as editable bracketed-paste text, background-output
blocks are skipped, and `Escape` clears the range. Enter continues to the child
unchanged while a command or alternate-screen program owns the PTY.

`block:toggle_collapse` affects only the active block in an explicit selection
in the current pane. It leaves other selected blocks unchanged and does nothing
without a retained completed selection, in normal mode, or on the alternate
screen. It has no default shortcut; a custom binding remains terminal input
when no valid collapse/expand target exists.

`block:collapse_selected` and `block:expand_selected` set a definite output state for
every explicitly selected completed block in the current pane. They have no default
shortcut and never enlarge the selection to the entire session. A custom binding stays
terminal input when its requested action has no available target. The review controls
also work while the prompt is dirty or busy, because organizing output does not send
terminal input. `Enter` inside review continues to leave the prompt untouched; use the
explicit output buttons or their focused `Space` activation.

Selection movement is deliberately minimal — it keeps the viewport where the
reader left it whenever the target block header is already on screen. Clicking
a row in the **Commands** sidebar stays an explicit "take me there" gesture and
still re-pins the block at the top.

Stepping newer past the newest block still exits block selection so the next
`Ctrl+Down` scrolls again, but a multi-block range collapses onto the newest
block first — one stray step can no longer discard a whole range — and the
exit is announced instead of happening silently. Selection movement no longer
re-pins the viewport. Because these context keys
are not bindable commands, they are also listed verbatim in the `Ctrl+Shift+/`
help panel, and every unbound command there (and in the command palette) now
shows the `block:*`-style id to write in `keybindings.toml` instead of the
word “unbound”.

In shortcut help (`Ctrl+Shift+/`), search by command name, ID or key chord.
Use the same category names as in the command palette. Try `cat:search alt+`
to see navigation keys, including shortcuts local to the Find query field.
When space permits, click a category to keep the rest of the query.
Click **All** to remove the category or **Clear** to remove every filter.
Combine terms to narrow the list. For example, `bound:no id:block:` lists
block commands without a shortcut, and `bound:yes` shows commands with
shortcuts. Chinese filters work too, as in `绑定：无 标识：block:`. The ID and
binding filters exclude fixed gestures that you cannot remap.

`Ctrl+Alt+P` (`session:recent`) alternates between the two most recently
visited tabs in this window. It skips closed tabs and returns to the focused
pane of each split, even after pinning or reordering. Switching panes within
a tab only updates the separate **Last Active Session** history. Tab visits
start fresh when the window opens.

Bindings in `~/.config/ember/keybindings.toml` override defaults. The file is
a flat TOML table:

```toml
"ctrl+shift+t" = "session:new"
"ctrl+alt+right" = "pane:focus_right"
"ctrl+alt+left" = "pane:focus_left"
"ctrl+0" = "font:reset"
"ctrl+shift+w" = "none" # remove a default binding
```

Chord parsing is shared with the other jterm terminals (`jterm_core`):
modifier order and aliases (`Control`, `Option`, `Cmd`/`Win`/`Meta`, `Enter`,
`Esc`, `ArrowLeft`, `PageUp`/`Prior` and similar) are normalized, `F1`–`F24`
and `Space` are bindable, and the sidebar chord may be spelled either
`"ctrl+\\"` or `"ctrl+backslash"` — both parse, and the word form is the
canonical spelling so the file never needs escaping. Assigning `none`,
`false`, `disabled`, `unbind` or an empty string removes a default binding.
Invalid entries are reported and skipped without discarding the other valid
overrides.

The file is capped at 256 KiB and opened through the same descriptor-based
persistence boundary as Ember's snapshots. A missing file still selects the
defaults; on Unix, a symlink, FIFO/device, multiply linked file, foreign-owned
file, or group/world-writable file is rejected without following or blocking on
the entry. Unsafe and oversized files produce a startup diagnostic and leave
the built-in bindings active.

The in-app help panel is generated from the active bindings, so it reflects
customizations. Copy, paste and keyboard font zoom use this same command path;
there are no separate hard-coded shortcuts that bypass user overrides.

Search results are capped at 20,000 matches to keep broad queries bounded.
When old scrollback must be reflowed after a width change, ember keeps the
results and navigation but suppresses any historical highlight whose raw
coordinate cannot yet be mapped exactly, rather than painting the wrong cell.
Block Mode chrome no longer shares that suppression: the identity viewport now
carries exact per-display-row provenance, so cards, stripes and badges survive
scrolling back over ordinary soft-wrapped output instead of disappearing
exactly when history is being read. Painting and every pointer hit test choose
their chrome through one rule, and both chrome sources agree on card
ownership — which rows belong to which block, and therefore which card a click
selects — including the awkward row a command shares with the next prompt when
its output ended without a newline. The newest input card's six-row floor stays where
it belongs — in the block model's line-id space, shared with the raw path —
and the projected path resolves that end through the viewport rather than
re-deriving a floor in display rows, which collapsed rows and reflow make
meaningless. An end that does not resolve means the card is genuinely clipped,
so it covers the rows it owns and declines to draw a finished bottom edge
rather than guessing one. Three sweeps guard this: a differential comparing
both chrome sources (card ownership, plus the live card's bottom edge) across
a grid of widths, heights, output shapes, screen repaints and scroll offsets
wherever both can answer; an invariant on collapsed projections, where only
one source answers, that the newest card never extends past its own content;
and a top-clipped repro for a running command that repaints the screen.
Restoring chrome here also closes a mouse-routing leak: with no chrome the
pointer path treated the whole grid as application-owned, so mouse events went
to the child program while the user was reading scrollback. One decorative difference is deliberate: a card whose successor's
prompt begins mid-row keeps its closed bottom edge on the raw path but not on
the projected one, which refuses to draw a boundary through output it cannot
prove has ended. That shifts such a card's painted bottom by one gap; row
ownership, and therefore which card a click selects, is identical either way.

## Shell integration (OSC 133)

Block Mode, prompt navigation, semantic command history, completion badges and
failed-command actions require the shell to report command boundaries with
OSC 133. Ember prefers `jsh`, which emits those marks natively. A fallback shell
without integration still works as an ordinary terminal, but it cannot produce
command blocks; block actions and Block Search say so explicitly and point to
**Install or update jsh** in the command palette instead of presenting an empty
query as if nothing matched.

A custom bash/zsh integration needs four marks: `A` before the prompt, `B` after
the prompt, `C` when execution begins, and `D;<exit>` when it ends. Optional
command/cwd/id fields improve replay and lifecycle diagnostics, but they never
authorize execution unless Ember captured them exactly.

Every metadata key names one slot, and a slot may be filled once. `id`,
`jsh_id`, `execution_id` and `command_id` are the same slot; so are
`cmdline_url`/`command_url`/`command`/`cmdline`, `cwd`/`cwd_url`,
`duration`/`duration_ms` and `cmd_truncated`/`command_truncated`. A repeated
slot is treated as absent rather than as its last value — except
`cmd_truncated`, where a repeat means truncated, because "absent" would claim a
shortened command is complete and re-enable Run Again on a prefix. A `D` packet
may carry one exit status, positionally or named; a second one reports no
status at all rather than letting `D;1;exit=0` show a failure as a success.

Writing to jsh's durable execution journal needs more than an id. `C` must
carry `id`, `session_id`, `seq` and `started_at_ms` together — jsh sends all
four — and Ember captures that identity at `C` only. jsh sends none of the
three extra slots on `D`, so a completion packet can never mint one; a
lifecycle assembled there would name a start generation the terminal never
saw. A shell that reports no identity still gets blocks, badges, history and
replay; it just contributes no journal rows.

jsh also announces which session owns its journal with `OSC 7770;<session-id>`.
Ember passes `--session` when it launches jsh itself, but a jsh started by hand
inside another shell owns a different journal; the announce is how the pane's
Commands sidebar finds it instead of reading an empty history under the pane's
own id.

## Installing and updating jsh

ember prefers its companion shell [`jsh`](https://github.com/beamiter/jsh) and
falls back to bash only when it cannot find one. The palette command
**Install or update jsh** runs the installer in its own session: the session is
the progress UI, so it can be interrupted with Ctrl+C and it waits for Enter
before closing, instead of a failure flashing past.

The installer is embedded in the binary, so a machine that has never had jsh can
still bootstrap one. It verifies the download's checksum, swaps the binary in
with `rename(2)` — **shells that are already running keep the version they
started with; new sessions pick up the new one** — keeps the previous binary for
rollback, and reports when `PATH` resolves `jsh` to some other binary of the
same name rather than this shell.

When jsh is missing or a newer one is published, a dismissible row appears under
the tab bar with the same action. The check runs on a worker thread, never
installs anything by itself, and stays silent when it cannot reach the network.
`jsh_update_check = "daily"` (the default) reuses the installer's own cache
(`~/.cache/jsh/update-check.json`), so several jterms open at once still cost one
request a day; `"startup"` asks every launch and `"never"` disables the check.

## Remote hosts and containers

Ctrl+Shift+S opens the remote host picker. An entry in the config file names an
ssh destination or a running container, and choosing one opens it in a new
session:

```toml
[[remote_hosts]]
name = "devbox"
host = "dev.example.com"
user = "yj"
deploy = "persist"
ssh_args = ["-p", "22"]

[[remote_hosts]]
name = "myubuntu"
host = "myubuntu"      # a running container's name
docker = true
deploy = "persist"
```

These two are also what a config file with no `remote_hosts` key starts with:
the two mistakes the grammar cannot forgive are invisible in an empty list —
the port belongs in `ssh_args`, never as `host = "box:22"`, and the login
belongs in `user`, never as `host = "root@box"`. An explicit list wins,
`remote_hosts = []` included, so hosts deleted in the panel stay deleted.

The Remote tab of the Settings panel adds, edits and removes these entries
without editing the file by hand; the less common fields (`ssh_args`,
`session`, `remote_shell`, `deploy_artifact`) stay config-file only and survive
the panel untouched.

Invalid or temporarily incomplete entries are preserved when Settings saves,
so correcting a field never destroys the rest of that host. A single
application-level gate combines the shared connection grammar with bounded,
visually safe text and is rechecked by the picker, connection launcher, and
remote Files backend before any process is started. App-owned length, control,
and visual-format checks run before shared semantic validation, so an unknown
`deploy` draft cannot inject its raw, oversized, or direction-changing value
into an error shown by the UI. The first 128 entries may
be active; later entries still round-trip and remain editable but are shown as
unavailable, and Settings disables Add until the count is back below 128.
Picker and Settings render at most 256 rows at once (so entry 129 remains
visible with its inactive diagnosis); any further drafts stay byte-for-byte in
memory and on disk and the UI reports how many were omitted from that bounded
view. Save feedback separately counts invalid active drafts and retained
over-limit drafts. Runtime-only errors use a neutral bounded host label rather
than inventing an index.

`deploy = "off"` (the default) connects plainly and runs `remote_shell`
(default `jsh`) as found on the destination. `"persist"` and `"incognito"`
bring jsh along through the family's `jsh-remote.sh`: when the local jsh is a
static build — which a Linux install now is — it lends itself, so nothing is
fetched from anywhere and the far side runs exactly the version that sent it.
Persist keeps jsh's dot-files and a cached binary in the destination's `$HOME`
so the next connection skips the transfer; incognito sandboxes `$HOME` and
deletes it on exit — inside a container the sandbox lives in its tmpfs, so
`docker diff` stays empty. An entry the config grammar rejects is shown in the
picker with its reason rather than hidden.

The grammar, validation and argv are shared with the whole jterm family
(`jterm_core::jsh_remote::RemoteHostConfig`); typing `ssh host` or
`docker exec -it name bash` into a jsh prompt reaches the same machinery with
no configuration at all.

The **Files** sidebar browses these hosts natively: a location selector next
to the refresh button switches the tree between **Local** and every configured
`ssh:` / `docker:` entry. Remote listing runs the system `ssh` / `docker`
binaries feeding a small POSIX sh probe script (`sh -s -- <op> ...` on the far
side, script on stdin, arguments single-quote-escaped), the same philosophy as
the jsh-remote launcher — no sshfs, no agent, no extra dependencies, and the
same dotfile/sorting/truncation policy as local scans. Right-clicking a row
(or the current-directory header) offers **New File**, **New Folder**,
**Rename**, **Delete**, **Copy**, **Cut**, **Paste** and **Refresh**, executed
on a bounded background worker against either backend, and switching location
re-roots the tree at the remote home directory once the probe answers. Paste
also works across locations: remote→local **downloads**, local→remote
**uploads**, and remote→remote relays through a unique local temp file —
streamed in 64 KiB chunks with a 512 MiB cap (directories travel as tar
streams, regular files land via a write-then-rename partial file, never
overwriting an existing target, including a dangling symbolic link), with cut
becoming copy-then-delete and any partial success reported as such. While a
transfer runs, the sidebar shows a live busy row (Downloading/Uploading …
with transferred bytes, and the total for
uploads) with a ✕ button that cancels it — the in-flight child is killed,
local partial files are cleaned up, and the outcome is reported as a neutral
Cancelled rather than an error. The context menu also offers **Copy Path**, copying
the row's full path (plain, unprefixed for remote rows) to the system
clipboard. Root-level directories use `/` as their tar parent rather than an
empty `-C` operand. The v7 probe receives directory archives in private staging,
validates one matching directory root, and atomically publishes without replacing
a racing destination; `stat` answers cheap remote existence checks without
opening FIFOs or other special leaves for a size read.
You can also drag files and folders from the OS file manager
straight onto the tree: dropping onto a row targets that directory (a file row
targets its parent, blank space the current root), a hover hint shows the
destination, drops are capped at 256 items and 512 MiB total, and the import
runs through the same copy/upload pipeline with progress and cancellation.
The **Hidden** header toggle opts into dot-prefixed entries for both local and
remote trees. Each change starts a fresh generation-stamped root scan, clears
row selection that may no longer be visible, and rejects results issued under
the previous visibility policy.
Rows support multi-select (ctrl+click toggles, shift+click extends a range in
visible order): Delete/Copy/Cut/Copy Path act on the whole selection (delete
asks once with a count and up to five names), batch paste iterates items with
per-item AlreadyExists refusal and a summary status (2 of 5 items failed: …), and
batch cut deletes only successfully-copied sources. A 🔍 toggle in the Files
header opens a type-to-filter row that prunes the loaded tree client-side
(case-insensitive name substring, matches plus auto-expanded ancestors,
expansion state restored on clear, no new scans — identical for local and
remote listings).

Local Rename and downloaded-file publication use Linux
`renameat2(RENAME_NOREPLACE)`: a destination created by another process after
the friendly existence check wins intact instead of being overwritten by the
commit. On a kernel or filesystem without that atomic primitive, the operation
fails closed rather than falling back to a racy rename.
Transfer staging names are reserved owner-only with exclusive create before
their producer starts, so partial content is not published by a permissive
umask, and a planted hidden symlink is refused without touching its target or
leaving a child process to reap. The downloaded regular file retains that
owner-only mode when its staging inode is published. These private names have
a fixed-size basename independent of the transferred name, so a valid
filesystem-limit name remains transferable; occupied candidates are retried
without unlinking them or starting the producer, and cleanup verifies the
reserved inode before unlinking so a replaced candidate survives.
Remote-to-remote relays use the same reserved owner-only scratch inode for
both legs, rather than deleting a guessed path in the system temp directory.
Remote regular-file uploads likewise receive bytes inside a private same-parent
directory and publish the mode-0600 payload with an atomic no-replace hard link;
a destination created after preflight wins intact instead of being overwritten
by `mv`. Direct uploads and remote relays carry a unique client transfer token;
cancel/timeout cleanup enumerates only that upload's 32 candidates, refuses
symbolic links, and cannot remove the final target or another concurrent upload.
Remote directory uploads and relays follow the same token-scoped pattern: tar
extracts only inside a private 0700 same-parent directory, one matching
non-symlink root is required. Remote rename and copy (files and directories),
and directory upload publication, require Linux, Python 3, libc `renameat2`,
and target-filesystem support for `RENAME_NOREPLACE`. A small private directory
checks the actual destination filesystem before transferring/extracting data.
Missing capability, unsupported filesystems, and cross-device renames fail
explicitly; there is no check-then-rename fallback and no automatic software
installation. Browsing, new-file creation and single-file upload do not require
Python; single-file upload publishes with an atomic no-replace hard link.
Process-group cleanup covers members of the owned group. Nonblocking pipe
I/O has separate deadline/cancellation bounds even if a descendant escapes
with `setsid`; this does not promise to terminate that escaped session.

Directory refresh is stale-while-revalidate: the last-good rows, expanded
subtrees and pagination remain usable while a new local or remote listing is
in flight. Surviving directories are reconciled in place by path and type;
refresh failures leave that snapshot visible with an inline **Retry** action;
F5 refreshes only when the pointer is over Files and a tree row owns actual
keyboard focus; a terminal, filter/path editor, or popup keeps the key. Every
directory request also carries a per-path revision and a
cancellation token, so a newer request retires queued work and kills the
process group of an older slow SSH/Docker probe instead of merely ignoring its
eventual result. Reconciliation removes vanished selections and revokes delayed
menu/dialog intents before they can act on a stale remote path. When a failed
refresh leaves a last-good snapshot visible, browsing, copying its displayed
path and Retry remain available, while filesystem actions wait for a successful
revalidation so a reused remote pathname cannot target a different object.

The second Remote Files evolution pass also hard-bounds scheduling: at most 64
directory requests may wait behind the two scan workers, and the serialized
filesystem-operation queue has the same 64-item ceiling. Root/navigation work
supersedes the old generation; visible Retry work may jump lazy expansion, but
a bounded burst rule always lets queued lazy work progress. Repeated requests
for one path are physically coalesced, and collapsing a still-loading directory
cancels and removes its invisible probe. The sidebar reports authoritative
pending/queued counts during bursts. Every successful directory snapshot keeps
a monotonic completion timestamp, so Refreshing/StaleError rows disclose the
age of the last-good data. Successful create/copy/rename/upload operations
refresh only their exact materialized parent and focus the confirmed destination
after reconciliation.

The third pass makes remote navigation transactional. Switching endpoints
stages both home discovery and the first root listing; entering a directory, a
breadcrumb, Home/Up, or Back/Forward first scans a generation-stamped
candidate while the current root, selection, expansion state, and
last-good rows remain untouched. Only the matching successful result commits;
a failure or out-of-order completion leaves the old authority/tree usable and
leaves history unchanged. Successful navigation keeps a 32-entry success-only
history and reuses up to eight authority-bound root snapshots before
reconciling the fresh listing. The header provides Back/Forward, clickable
breadcrumbs, and a Ctrl+L absolute-path editor; typed paths are UTF-8/length
bounded, lexically normalized, and reject relative, root-escaping, control, and
bidi-spoofing input. Remote snapshots older than 60 seconds are revalidated
stale-while-revalidate in a five-second, two-directory visible-work budget.
Retryable failures use a capped 1/2/4/8/16/30-second automatic cooldown
(explicit Retry can make one deliberate attempt), while non-retryable failures
do not loop in the background. The sidebar separates queue and execution
latency for the last authoritative scan, and cache entries affected by
filesystem operations are invalidated at their exact materialized directory.

Remote browsing is independent of terminal input: double-click enters the
directory in Files without injecting `cd` into a PTY. Local Files can follow
the focused shell's working directory (the pin/follow toggle); explicit
navigation, breadcrumbs, Back/Forward, Up, Home, and the path editor pause
follow. Double-click or Enter on a local file opens it with the trusted
system opener (`xdg-open`). Remote files cannot be opened that way. **↑** /
**Home** (or **Alt+Up** / **Alt+Home** with a focused tree row and the Files
panel hovered) navigate the Files root. These actions never inject `cd` into
an unrelated PTY. Remote home output is strict
UTF-8, single-line and absolute. Probe/OS failures shown in the tree are mapped
to stable retry-oriented classes; untrusted diagnostics are single-line,
credential-redacted, control/bidi-cleaned, and truncated on Unicode character
boundaries. With Files hovered, a tree row actually focused, and no
filter/path editor/menu owning focus, Arrow Up/Down move row focus, Shift+Up/Down
extend a range, Left/Right collapse/expand or enter a child, Enter opens a local
file or enters a directory, F2 renames, Delete confirms deletion, and Ctrl+L
opens the path editor; terminal/text/popup input is never captured. Clicking a
split pane header reveals that session's directory in Files (drag still rearranges).

The v4 remote list protocol applies the requested hidden-file policy and
`MAX_DIRECTORY_ENTRIES + 1` row ceiling on the far side, preserving an explicit
truncation signal without streaming an unbounded directory over SSH. Symlinks
are classified before directories and therefore never become expandable rows.
Untrusted list output must contain exact UTF-8 basenames; invalid encodings,
oversized operands, dangerous components and duplicate/colliding names are
dropped rather than lossy-decoded into a different operable path.

An interactive terminal that is already running a manually typed `ssh`
command can also move Files to that destination automatically. The authority
is the focused session's real foreground process argv read through `/proc`;
terminal text, titles, OSC command/cwd reports, and Ember-created managed
remote panes are never accepted as proof of an SSH connection. Direct
`ssh TARGET -p 22`, explicit `-S` / `ControlPath`, and the constrained
`jsh-remote.sh` launcher shape are recognized. Ember first runs the remote-home
probe in non-interactive BatchMode while leaving the current tree visible. A
failure therefore keeps the old location unchanged and offers a Retry action
in the toast plus a persistent **Retry SSH Files** control in the Files
header, with the reminder that a key, agent, or live ControlMaster socket is
required. Probe results are consumed only after the frame's Files and pane-
focus interactions, so a same-frame click cannot be overwritten. Exiting SSH
does not force Files back to Local.

Observed ControlPath material is execution-only: the stable saved/temporary
profile identity never contains the live socket. Every scan, operation,
clipboard source, transfer leg, drop, and terminal action freezes the matching
execution overlay. A uniquely matching saved profile is preferred; otherwise
the selector shows an independent `(temporary)` location that survives config
reordering. Saved and temporary forms of the same stable SSH transport are one
filesystem namespace, so Copy/Cut can use direct copy/rename and retain the
live socket instead of relaying. If Files is already on that namespace, an
identical overlay reveals it immediately; a new socket is staged and probed
first, then rebound in place without changing the current root, loaded rows,
or expansion state. A failed or stale upgrade retains both the old tree and
old socket. Long DSW-style labels use safe middle elision (for example
`root@dsw…aliyuncs.com`) while the complete bounded endpoint remains in the
location tooltip.
Observed ControlPath values are replayed only when absolute or in strict
`~/...` form; cwd-relative sockets such as `./cm` are rejected because Ember
cannot safely recover the original SSH process's working-directory semantics.

The Files header also makes the terminal boundary explicit. On **Local**, **Open
terminal here** creates a new interactive tab whose cwd is the current tree
root. On `ssh:` / `docker:`, **Connect terminal (profile default)** opens the
selected profile through the same validated remote launcher as Ctrl+Shift+S;
it intentionally starts in that profile's normal default directory rather than
pretending the independently browsed Files path belongs to the new PTY. A
process-observed temporary SSH location instead offers **Connect terminal (SSH
login)** and opens a plain interactive `ssh -t` login with its validated
connection arguments/live ControlPath, without deploying jsh or inventing a
remote command. A saved SSH location currently rebound to a live ControlPath
uses that same plain-login action and exact socket; only a saved location with
no live overlay uses its configured deploy/default behavior.

Remote Files locations are reconciled by complete profile identity when
Settings adds, removes, edits, or reorders entries. A uniquely moved profile
keeps its tree and file clipboard while its config index is remapped. If the old
profile is missing, changed, duplicated, invalid, or moved beyond the active
limit, Ember fails closed to **Local**, invalidates the old remote selection
and queued/in-flight tree authority, and reports the recovery. The clipboard
source is reconciled independently: a different exact/unique/valid profile is
remapped and retained (with its intent token), while only an unprovable source
is cleared.
A remote-home probe failure follows the same recovery instead of leaving an
empty, unusable remote tree selected.
File-menu actions and the New/Rename/Delete dialogs are stamped with both that
tree generation and its complete location identity. Changing roots or failing
over from an edited remote profile closes/rejects the old intent, so a retained
path cannot later execute against Local or a different host.

File Copy/Cut state also has an intent identity independent of its payload.
Every new Copy or Cut receives a fresh token (even when the selected paths are
identical), and a slow paste may clear or shrink the clipboard only if that
exact token is still current. Safe remote-profile reorders remap the payload
while preserving its token. File operations use a separate location-authority
generation from tree scans, so Refresh or a local cwd/root update cannot leave
a completed transfer's progress/Cancel row behind or suppress safe clipboard
settlement; actually leaving/replacing the backend still rejects all late UI
effects.

## Security notes

The shared scanner enforces the [bounded control-string policy](docs/BOUNDED_PARSER.md) for complete and fragmented input, including intentional oversized/cancelled Kitty response changes and validation limits.

- OSC 52 clipboard writes and reads are disabled by default; each direction
  requires its corresponding option to be set to `true` explicitly.
- MIME-aware OSC 5522 data reads are authorized only by a short-lived,
  single-use token created by an actual user paste action. The token is scoped
  to the MIME types announced for that paste.
- Multiline or large text paste asks for confirmation by default.
- Carriage returns are normalized before that policy is evaluated, and UI
  commands place their submit key outside bracketed-paste markers.
- Embedded bracketed-paste terminators are removed before forwarding data.
- Session snapshots enforce size, count, field, layout-depth, and cumulative
  text budgets while decoding, before any shell is restored. Invalid snapshots
  are preserved as side-by-side backups instead of silently replaced.
- Instance locks and execution journals reject symbolic links, hard links and
  non-regular files before mutation.
- Desktop notifications use a bounded worker and always reap or time out the
  external `notify-send` helper. OSC 9 and OSC 777 title and body are sanitised
  and length-bounded where the terminal parses them: they are drawn by the
  desktop's notification server, which applies none of the terminal's own
  display rules, so control characters and bidi overrides are replaced with
  U+FFFD rather than forwarded.
- Working directories reported by the shell — OSC 7 and the OSC 133 `C`/`D`
  `cwd` field — are bounded and refuse control characters and invisible or
  bidirectional formatting. A recorded cwd is drawn in the pane header and is
  the directory a session split from that block starts in, so its displayed
  spelling has to be the directory it names.
- Custom-theme names are restricted to one safe filename component; theme
  saves replace symlinks rather than following them outside the theme directory.
- Hold Ctrl over a path or link to underline it and see its target. Click
  while holding Ctrl to open it. Releasing Ctrl or moving away clears the
  hint and preserves any underlines printed by the terminal program.
- The two helpers command correction may run automatically (`bash`,
  `apt-cache`) are resolved through `jterm_core::helper`'s trust predicate,
  which refuses a group/world-writable file, a file owned by a third user, and
  any such directory on the path to it. Ember's own predicate, replaced on
  2026-08-29, answered "trusted" for a binary owned by another account at mode
  0755: on a shared machine, a hostile `bash` placed earlier on `PATH` was
  spawned automatically by any failed command. Clamping the child's `PATH` was
  never a defence, because the helper was itself the hostile binary. The same
  predicate was wrong in the other direction under `sudo ember` or in a
  container, where it refused every root-owned system binary and silently
  produced no APT-verified corrections at all; both directions are fixed.
- A proposed correction may not hand a pipeline stage to a shell or interpreter
  the original command did not already feed. The previous check only asked
  whether a pipe character was *present*, so `curl … | head` could be
  "corrected" into `curl … | sh` with no new marker to detect.
- Every string the correction card renders — the model's reason, the failed
  command, and inline errors — is bounded and sanitised by the engine before it
  reaches the card, so a reply carrying a bidi override cannot reorder the text
  drawn beside a pre-filled, auto-focused command field. Destructive drafts are
  labelled rather than drawn in ordinary chrome.

Terminal output is untrusted input. Keep the read policy disabled unless a
workflow genuinely requires programmatic clipboard reads.

## Architecture

```text
PTY reader/writer threads
        │ bounded events
        ▼
TerminalState + parser ── dirty rows / snapshots ──► TerminalRenderer
        │                                               │
        │ responses                                     ▼
        └────────────────────────────────────── WGPU callbacks / Glow painter

TerminalApp coordinates tabs, panes, input, search, config and persistence.
```

`HistoryProjection` keeps an allocation-sharing identity fast path and provides
fail-closed raw/display origins for renderer consumers. In Block Mode, a
session-owned projection policy can splice finished output into synthetic
collapse summaries and, at normal density, insert one origin-free separator
row before each distinct command prompt. Both happen before viewport slicing,
with stable projected scroll anchors and without mutating terminal history.
Shared-row prompts and ambiguous reflow boundaries do not gain separators. Filter and Delete are
not implemented.

Important modules:

- `src/terminal/` — grid, parser, modes, selection and scrollback
- `src/pty.rs`, `src/shell.rs` — PTY lifecycle and bounded background I/O
- `src/session_manager.rs`, `src/layout.rs` — tabs, restore and pane mapping
- `src/ui.rs`, `src/gpu/` — terminal layout, glyph atlas and rendering pipeline
- `src/app/` — input, UI coordination, config/session save and window behavior
- `src/config.rs`, `src/keybindings.rs`, `src/theme.rs` — customization

## Development and verification

```bash
cargo fmt --all -- --check
cargo clippy -p ember --all-targets -- -D warnings
cargo test -p ember --all-targets
cargo test --locked --bin ember jvide_title  # 单独验证 JVide 自动标题的隐私规则
cargo build -p ember --release
bash scripts/test-install-paths.sh
bash scripts/security-check.sh
```

`scripts/security-check.sh` is the dependency and shell-script gate. `--policy`
runs `cargo metadata --locked`, `cargo deny --locked check` against
[`deny.toml`](deny.toml) — licence allow-list, wildcard ban, and an `allow-git`
list that pins the exact `jterm_core` and `jagent` revisions — and
`cargo tree --locked --duplicates`. `--audit` runs `cargo audit --deny
warnings`, so a new unmaintained, unsound or yanked advisory fails rather than
being reported and ignored; the exceptions live in
[`.cargo/audit.toml`](.cargo/audit.toml) and are held identical to
`deny.toml`'s. `--shell` runs `bash -n` and `shellcheck` over every script
below `scripts/`, including the installer ember ships. It needs `cargo-deny`
0.20.2, `cargo-audit` 0.22.2 and the distribution's `shellcheck`.

Criterion benchmarks, including deep-scrollback resize/reflow with a forced
viewport cache miss, live in `benches/terminal_benchmark.rs`:

```bash
cargo bench
```

GitHub Actions runs formatting, Clippy, tests and a release build, and a
separate scheduled workflow runs the RustSec audit through
`scripts/security-check.sh --audit`. Please add a
focused regression test for parser, input or persistence changes whenever the
behavior can be exercised without a desktop session.

## License

ember is dual-licensed under **MIT OR Apache-2.0**; pick either at your option.
Full texts are in [`LICENSE-MIT`](LICENSE-MIT) and
[`LICENSE-APACHE`](LICENSE-APACHE). Contributions are accepted under the same
dual terms.

### Source install upgrades

`./scripts/install.sh` installs the executable to `~/.local/bin` by default.
`--prefix PATH` selects `PATH/bin`; `--bin-dir PATH` overrides only the binary
directory. Existing binaries are replaced atomically.

The configuration is installed to `${XDG_CONFIG_HOME:-$HOME/.config}/ember/config.toml`.
A missing config is created from the bundled defaults. An existing config
without an installation record is adopted unchanged. The installer records its
template beside the config in `.config.toml.installed-defaults`; subsequent
installs compare the old and new **template fields**, including nested tables.
Changes only to values, comments, ordering, or array lengths keep the config
byte-for-byte and create no backup. Optional sections, custom colors, and fields
materialized by the running application do not count as a template update.
Added, removed, or renamed template fields trigger a private
`config.toml.backup.<unique suffix>` copy and atomic replacement with the new
defaults, unless the current config already has the new fields. The template
record advances only after a successful update. Copy selected custom settings
back from the backup after a field change, or use `--no-config` to skip both
config and template-record updates.

Comparison uses Python 3.11+ `tomllib`, or `tomli` on older Python 3 versions.
If the parser is unavailable or either file cannot be parsed, the installer
reports the reason and keeps the existing config. Symlinked configs are left
unchanged. `--dry-run` does not write binaries, configs, or backups.

An already-running terminal keeps its current process; restart it to use the new
binary and configuration. If an older copy comes first in PATH, the installer
prints the conflicting path.

## Agent session manager

The **Agent command center** adds shared local aliases, tags and reversible
archiving, project summaries, structured search and a link to the worktree Tasks
dashboard. **Organize this conversation → Save details** persists names and tags
across all four terminals; **Reset** preserves control over unsaved drafts.
Search supports `provider:codex tag:review`, `project:core`, `is:pinned`, quoted
phrases and exclusions such as `-tag:blocked`. The Tasks dashboard adds provider
and project filters, six sort modes and stable **Next needs you** navigation.
See the [Agent management guide](docs/agent-management.md).

Press **Ctrl+Shift+Alt+G** or choose **Agent Sessions** from the command palette
to find existing Codex and Claude CLI conversations across all projects. Search
by title, project, branch, session ID or latest context; narrow the list by
provider and recorded state. **Observed live only** independently filters to
exact local process matches from the latest refresh. The overview shows session,
waiting and live CLI conversation counts (several processes holding one
conversation count once).
**This folder + subfolders** scopes the list to the local directory captured
when the manager opened; it stays fixed during inspection and refresh.
**Best match** ranks session IDs and titles ahead of incidental message text;
**Recent** and **Live first** provide alternate orderings. Editing a query or
filter selects its first result, while automatic refresh preserves your selected
conversation and reading position. A refresh never moves the selection to another
conversation: if the selected one is archived elsewhere, filtered out or removed,
the details pane says it is no longer in this view and Resume and organization
stay paused until you select again. **Clear filters** returns to Active library
conversations across all projects; the archive selector also offers Archived and All.
Searches may be up to 4,096 bytes; a longer paste stays visibly over the limit
with an explanation and no results, instead of silently losing its final terms.
Search normalization is shared with the other terminals and unchanged discovery
snapshots reuse the existing index and projection.

Pin a conversation with **☆ Pin session** in its details; a star marks pinned
rows. Pins now use the shared source-qualified workspace database and persist
across frontends and app restarts. **Previously resumed** and **Recently resumed**
retain the legacy recorded resume history for migration; new workspace activity
is reflected in the sidebar's recent conversations and managed runtime state. Pins lead the empty **Best match** list;
search text and explicit sorting retain their usual ordering. Saving and syncing
run in a worker, and an error is shown if a durable update fails. Organize controls
pause only while your own change is saving, not during the periodic reload from
other terminals. Names and tags are checked as you type against their byte limits.
Merely viewing, pinning, or failing to launch a session does not create a
resume-history entry.

Selecting a conversation checks its directory and installed CLI asynchronously.
The detail panel shows checking, ready, or a precise missing-directory/CLI
message. Confirming performs a fresh check before the new tab opens; changing
the selection or closing the manager cancels a pending confirmation. An already
open tab can still be switched to when the CLI installation is unavailable.

Select a row with the mouse or arrow keys, inspect its directory and command,
then press **Enter** or **Resume in New Tab**. Ember starts the provider CLI
with the exact session ID and original working directory in a new focused tab.
No shell interpolation or manually copied resume command is required.
If the conversation already has a live tab in this window, confirming switches
to that tab instead of launching a duplicate CLI. If the latest scan observed a CLI
process elsewhere already holding the conversation, the first Resume only shows
that warning; **Resume anyway** (or Enter again) for that same conversation starts
a second CLI on the same history, while selecting another row, a refresh that
removes it, **Cancel** or **Escape** dismisses it. A quick repeat such as a
double-click is ignored, and a confirmation covers only the attempt it starts.
The details show the exact resume command, computed by the background readiness
check and including an `env CODEX_HOME=…` override when needed; **Copy
command** and **Copy path** confirm with a short “Copied …” note.

Discovery runs off the UI thread. While the manager is open it rescans five
seconds after the previous scan finished and reloads the shared library at the
same time; opening the manager, **F5** and **Refresh** do both at once.
**Ctrl+L** focuses search; **Page Up / Page Down** and **Home / End** navigate long
lists. **Escape** first leaves a focused search or name/tag editor, then dismisses
a pending live-process warning, and otherwise closes the manager. Empty sources,
partial discovery and unavailable resume directories are explained in the
manager. State labels describe the last recorded provider event; they do not
assert that a process is still running. Separate **LIVE / PID** badges require
an exact session-ID match to an actual local CLI process. No API key or model
call is needed.
The configurable action is `agent:sessions`. The Tasks panel's **Conversation
library** button opens or focuses the manager; it never closes it. The existing
Agent and Tasks surfaces remain available.


### Antigravity CLI 主屏阅读

在本地终端运行 `agy` 开始对话。用 `agy --continue`（或 `agy -c`）继续最近的会话，
用 `agy --resume <ID>` 或 `agy --conversation <ID>` 恢复指定会话。带初始问题启动可用
`agy -i "解释这个项目的测试入口"`。主屏会话支持滚轮、`PageUp` / `PageDown` 和选取复制。
翻到顶部时只显示本次命令的输出。
切到备用屏后，翻页由 agy 处理。未登录时，agy 1.6.4 会先显示登录选项。
可以用上下键移动，按两次 `Ctrl+C` 退出。`agy agentview --needs-you` 使用原生会话导航。
`agy -p`、`--print`、`--prompt`、`--hub` 和管理子命令均不启用对话阅读。
缩放窗口时，打印任务和 Agent View 会直接更新尺寸，不等待主屏对话的重绘间隔。
用 `JTERM_AGENT_SCROLLBACK=0` 启动终端可关闭主屏阅读适配。

### Claude / Codex CLI 会话滚动

本地终端默认让 Claude 使用 classic renderer。Codex 按自己的 `[tui]` 设置选择渲染模式，
支持备用屏幕的侧栏及其中的图片预览。主屏会话可拖动右侧滑轨阅读历史，
滚动范围受终端的 scrollback 容量限制。
新会话、任务终端和恢复的会话采用相同设置，不改写 CLI 配置文件。

在 Codex CLI 0.179.0 的输入框中执行 `/agents` 可打开 Command Center。聚焦文件预览时，按 `Ctrl+X` 再按 `c` 可回到输入框。

本地全屏 Codex 支持 Command Center、对话和文件预览分别滚动。将鼠标移到要阅读的栏上滚动，分隔线和其他栏保持原位。连续滚动和反向滚动会缩短过渡时间，避免画面落后于滚轮。每格滚动的距离仍由 Codex 决定。切换文件、调整窗口或多栏同时变化时，如果无法确认哪个区域在滚动，终端直接显示最新画面。

在本地全屏 Codex CLI 会话中，可以直接操作回复和侧栏里的图片。

- **左键单击** 用系统默认图片查看器打开预览图。
- **`Ctrl` + 左键单击** 复制预览图到剪贴板。已有的链接仍优先按链接处理。
- **`Ctrl+Shift+V` 或 `Shift+Insert`** 粘贴文字或将剪贴板中的截图添加为附件。
- **`Shift+Enter`** 在输入框里换行，继续编辑草稿。

打开或复制的图片保留 Codex 发给终端的像素，分辨率可能低于原文件。
图片粘贴已在 Codex CLI 0.179.0 上验证。使用旧版时可直接按 `Ctrl+V` 让 Codex 读取截图。
图片剪贴板功能在 X11 下使用 `xclip`，在 Wayland 下使用 `wl-clipboard`。

通过 SSH 连接后，在远端全屏 Codex CLI 中按 **`Ctrl+V`** 可添加本机截图。看到 `[Image #1]` 后再发送。
终端会复用已有 SSH 连接，或对已信任的主机使用免交互认证，无需转发 X11。
仅上传纯图片剪贴板中的 PNG、JPEG、WebP 或 GIF，单张上限 8 MiB。
图片保存在远端私有目录 `/tmp/jterm-codex-<随机值>/`，供稍后提交时读取，直至用户或系统清理。
此流程已用 Codex CLI 0.180.0 验证。

在 Codex CLI 的全屏备用屏幕中，单击回复里由 Codex 标出的图片链接即可在其右侧栏预览。
在本地全屏 Codex CLI 0.180.0 中，按 `Ctrl+X` 再按 `t` 打开 **Open in sidebar**。
用方向键选中 **Files** 下的文件，按 `Enter` 只在侧栏预览。单击回复里的文件链接也能预览。
要编辑源码或文本文件，在列表中直接按 `e`，或在预览获得焦点后按 `e`。Vim9 会打开原文件，沿用你的 `~/.vimrc` 和插件。
用 `:wq` 保存退出，或用 `:q` 退出未修改的文件，回到原会话和预览。无法核对原文件路径时不会启动 Vim。
打开预览后，按 `Ctrl+X` 再按 `s` 聚焦侧栏，按 `Ctrl+X` 再按 `z` 可放大或还原预览。
按 `Ctrl+X` 再按 `c` 回到主输入框。
打开多张图片后，侧栏有焦点时用 `←` / `→` 切换，按 `Esc` 关闭当前图片。
调整窗口大小后，Ember 按 Codex 的新布局显示图片，长图会适配显卡纹理上限。
这一路径只显示 Codex 通过 Kitty 图形协议发送的像素，不会让 Ember 另行读取链接文件。
使用 `--no-alt-screen` 时，可通过主屏对话里的「查看图片」确认预览本地文件。

本机前台运行 Codex CLI 时，鼠标移到回复中的 `sandbox:/mnt/data/…` 路径上会显示手形指针。单击路径即可在 Ember 右侧预览图片、报告、表格或 ZIP 文件，无需按 Ctrl。拖选文字不会打开文件。文件必须仍在本机的 `/mnt/data` 目录内，远程会话和指向目录外的符号链接不会触发打开。

在本地全屏 Codex 中，单击文件链接即可预览。按 `Ctrl+X` 再按 `s` 聚焦侧栏。当底栏同时显示 `c copy path` 和 `p show path` 时，可以使用下表中的快捷键。
按 `Ctrl+X` 再按 `z` 放大预览。在 Codex CLI 0.179.0 中，即使窗口仅有 20–24 列，只要放大后底部两行分别显示 `esc close` 和 `c copy path …`，快捷键仍可用。窗口更窄时请先加宽。没有路径视图的旧版（如 0.172.0-alpha.2）保留原生按键。

**Ember 原生侧栏**　在 Codex 的文件预览中按 `o`、双击文件标签，或点击底部的 **open with…**。右侧可查找和复制文本、切换 Markdown 源码与排版、缩放图片。点击终端后，快捷键交还终端。再次单击预览区即可继续操作。

| 在原生侧栏中操作 | 快捷键或按钮 |
| --- | --- |
| 翻页或切换工作表、数据库表、幻灯片、图像帧 | `Alt+PageUp`、`Alt+PageDown` 或 **Previous**、**Next** |
| 跳到第一页或最后一页 | `Alt+Home`、`Alt+End` |
| 跳到指定页 | 多页预览中按 `Ctrl+J` 或单击页码，输入数字并按 `Enter` |
| 重新读取当前页 | `Ctrl+R` 或 **Reload**。如果文件已缩短且当前页不存在，自动返回首页 |
| 用系统默认应用打开原文件 | `Ctrl+O` 或 **Open in default app** |
| 关闭预览，返回原会话 | `Esc` 或 **Close** |

即使预览解析失败，仍可重试或选择系统应用。等待系统应用启动时可以继续翻页。若系统报告打开失败，预览区会显示提示，原文件预览仍保留。[支持的格式、可选依赖和读取限制](docs/codex-native-preview.md)

KRA、KRZ 和 ORA 优先显示合并图。Sketch、ODG、OTG、FCStd 和 3MF 可查看内嵌缩略图。CBZ 按文件名中的数字顺序翻图，末尾保留文件清单。

CSV、TSV、TAB、PSV、XLSX、ODS 和 SQLite 每页最多显示 200 条记录并重复表头。宽表每 16 列一页，后续列组重复首列方便对照，翻完所有列再看下一批记录。工作簿和数据库按连续页码切换到下一张表。按 `Ctrl+J` 可直接跳到指定页。

侧栏还可以用翻页键切换 OBJ、STL 和 ASCII PLY 的四个视角，或在 GPX、KML 和 GeoJSON 的离线图形与原文之间切换。NPY、NPZ 可查看数组形状、类型和数值样本，ICS、IFB 与 vCard 文件按日程或联系人翻页。

**HTML 网页预览**　在源码侧栏按 `o` 或双击标签上的文件名，在独立的 WebKitGTK 窗口中渲染本地 `.html`、`.htm` 或 `.xhtml`。单击文件链接只看源码，不运行脚本。按 `Ctrl+R` 或 `F5` 刷新。按 `Esc` 依次收起查找栏和预览窗口，`Ctrl+W` 可直接关闭窗口。原会话和源码仍保留。

**页内查找**　按 `Ctrl+F` 或点击放大镜查找渲染后的文字，默认忽略大小写。按 `F3` 或在查找框中按 `Enter` 跳到下一处，加按 `Shift` 返回上一处，首尾循环。查找栏打开时，按 `Ctrl+I`（**Aa**）区分大小写，按 `Ctrl+B`（**Ab…**）限定词首。两项可组合。查找 `alpha` 时，词首模式会命中 `alphabet`，跳过 `xalpha`。

搜索词最长 1,024 个字符。若粘贴后显示 `Max 1024 chars`，请缩短并核对搜索词。每次跳转或刷新都会重新计数，页面脚本增删文字后也能查看最新结果。刷新时会保留查找词和选项，避免跳回第一处。收起查找栏后，按 `F3` 继续查找。切换文档会清除查找词和选项。

**缩放**　`Ctrl++` 或 `Ctrl+=` 放大，`Ctrl+-` 缩小，`Ctrl+0` 恢复 100%。数字小键盘上的加、减和零也可配合 `Ctrl` 使用。也可在标题栏用加减按钮调整 30% 到 300% 的缩放比例，点击百分比复位。刷新会保留缩放比例。

**Live**　网页预览默认自动更新。保存页面或已加载的本地资源后，连续保存会合并为一次刷新。加载期间的更改会等本次加载结束后再刷新。若当前段落有稳定的 HTML `id`，即使上方增删了内容，预览也会尽量把它留在屏幕原处。找不到该段落时恢复滚动偏移，旧版 WebKit 使用内置的位置恢复功能。

编辑器暂时移走页面时，Live 会保留已显示的内容并提示 **Waiting for page to be saved…**。即使在文件缺失时手动刷新，仍可修改查找词和选项。页面恢复后会按最新设置查找。只要同一页面仍请求此前加载过的样式表或脚本，它们稍后恢复时也会自动更新。每页最多监听 128 个文件，包括等待恢复的文件。

刷新会重新运行脚本，可能重置表单。点击 **Live** 或按 `Ctrl+Shift+R` 可暂停或恢复自动更新。用 `Alt+←` 和 `Alt+→` 在本地页面间后退和前进。标题栏显示当前文件，**Open in browser** 始终打开最初的文件。

预览支持 JavaScript，可加载页面同目录及子目录中的常用资源（不跟随符号链接，单个文件上限 64 MiB）。页面依赖 CDN 或上级目录资源时，点 **Open in browser** 或按 `Ctrl+O` 用系统浏览器打开原文件。Linux 原生预览使用 `/usr/bin/python3`，Debian/Ubuntu 上的可选依赖为 `python3-gi`、`gir1.2-gtk-3.0` 和 `gir1.2-webkit2-4.1`。预览组件不可用时，优先使用系统浏览器，最后交给 `xdg-open`。

| 操作 | 效果 |
| --- | --- |
| `h` | 按页查看文件、摘录、工具和导航快捷键。8 秒内再按一次翻页，停顿 8 秒后从第一页开始。 |
| `o` 或双击标签上的文件名 | HTML 打开网页预览，其他文件在 Ember 原生侧栏预览。可在预览中选择 **Open in default app**。 |
| `e` | 用 Vim9 编辑源码，包括 HTML、TSX 和 SVG。其他媒体仍用系统应用打开。 |
| 双击可见行号 | 用 Vim9 直接编辑该行。单击保留原本的预览操作。 |
| `f` | 打开文件所在目录。 |
| `y` | 复制 Markdown 引用，带绝对路径和识别到的行号，例如 `[app.rs:42-45](/work/app.rs#L42-L45)`。 |
| `x` | 复制带文件链接、行号和语言标记的 Markdown 代码块。 |
| `r` | 只复制源码，保留缩进并合并屏幕折行。 |
| `a` | 收集当前代码段，显示已收集数量，保持剪贴板不变。 |
| `i` | 核对合集，显示已收集数量或首个失效项的序号。 |
| `l`（小写 L） | 只复制合集中的 Markdown 链接，每行一个，带路径和行号。 |
| `w` | 按收集顺序复制所有链接和代码块。 |
| `0` | 复制合并后的 Markdown，标题仅含文件编号、文件名和行号，省去本机目录。 |
| `1`–`8` | 按收集顺序只复制指定的一段，标题省去本机目录。其他段落失效不影响复制。 |
| `9` | 原地合并同一文件内相邻或重叠的摘录，腾出空位。剪贴板保持不变。 |
| `n` | 在原文件中重新定位行号偏移的摘录，不写入剪贴板。 |
| `g` | 重新核对合集，移除所有内容已变或无法读取的摘录，保留其余摘录的顺序。 |
| `u` / `z` | 移除当前最后一段（不会撤销合并）/ 清空合集。 |
| `v` | 在当前文件打开 `:VimrcActions`，可搜索插件操作。 |
| `t` / `s` | 用 SimpleTree 定位当前文件，或用 SimpleFinderFiles 搜索项目文件。 |
| `b` / `d` | 用 SimpleGit 查看逐行提交记录，或对比当前文件与 HEAD。 |

五个插件快捷键和 `e` 采用相同的文件规则，沿用 `~/.vimrc`。缺少对应命令时仍可直接编辑。Git 视图需要已跟踪的文件。
Vim9 优先定位到高亮首行，临时标出可见的高亮范围。开始插入或切换文件时，标记自动消失。没有高亮时，滚动后定位到首个可见行号。
如果 Codex 标出了具体字符，Vim9 会在核对原文后跳到该列。窄栏隐藏行号时，滚动到首行右侧出现 `↑`。即使首行在文件中重复，`e` 和 `y` 也会用后续可见行核对位置。唯一匹配时直接定位到首行，底部带 `↓` 的未完折行也可用于定位。无法确认时由 Vim 自行恢复，`y` 只复制文件链接。

`x` 和 `r` 优先复制当前可见的高亮代码。没有高亮时，复制从首个可见行号开始的代码。窄栏隐藏行号时，如果高亮内容在文件里重复，会用可见的相邻行核对位置，只复制高亮部分。
既没有行号也没有高亮时，至少显示两个非空屏幕行，且可见内容须在原文中唯一匹配。在文件顶端，匹配须从第一行开始。
滚动后，确认首行右侧有 `↑`，并让首行从一条完整的非空代码行开始，即可用 `x`、`r` 复制或按 `a` 收集。若首行可能是折行的后半段，请加宽预览以显示行号。
复制前会核对本地 UTF-8 原文，文件上限为 1 MiB，选区上限为 256 个屏幕行和 64 KiB 源码。如果最后一行没显示完整、内容已变或路径指向符号链接，剪贴板保持不变。

**跨文件收集**　在实现文件和测试文件的预览中各按一次 `a`。想让 Codex 定位这两处代码时按 `l`，需要附上代码时按 `w`。两种格式都包含本地绝对路径，对外分享前请检查。
`a` 和 `x` 选取同一段代码。同一文件的不同范围可以分别加入，重复加入同一范围只会原位更新。合集最多 8 段，含链接、围栏和分隔符共 64 KiB。

**连续操作**　聚焦文件预览后，可以连按 `a`、`0` 收集并复制。连按 `a`、`z`、`l` 会先收集、再清空，最后因合集为空而保留剪贴板。
读取路径期间，后续的摘录快捷键按输入顺序等待。原预览恢复后才会继续处理。切换终端或前台进程会取消等待中的操作。通过路径视图打开编辑器或系统应用时，也会等原预览重新获得焦点。
同一选区连续按多次 `a` 时，首次成功摘录后会合并队列中紧接着的 `a`。如果中间按了 `z` 或 `u`，后面的 `a` 会重新读取。
搜索框和聊天输入框仍可正常输入这些字符。粘贴整串文字不会触发连按操作。

**快速输入后回车**　Codex CLI 0.179.0 可能把密集键入识别为粘贴，紧接着的回车会留在草稿里。先确认输入已显示、内容完整且尚未提交，再决定是否发送。
使用高速键盘或自动化输入时，可用 `codex -c disable_paste_burst=true` 启动单次会话。此选项会关闭 CLI 对连续字符的粘贴推断，未经括号粘贴协议标记的多行文本可能直接提交。粘贴多行内容时建议保留默认设置。

**减少重复上下文**　在同一文件里先收集第 8–10 行，再收集第 10–12 行。按 `0` 得到第 8–12 行，重叠的第 10 行只出现一次。按 `2` 仍能单独复制第 10–12 行。
`0` 按文件首次出现的顺序分组，组内按行号排列，只合并相邻或重叠的范围。分离的范围保持为独立代码块。不同目录中的同名文件用编号区分。执行 `g` 后保留的摘录按顺序重新编号。
数字键只省去标题中的目录。文件名和代码正文仍可能包含敏感信息，分享前请检查。

**腾出空位**　按 `9` 可将上例中的两段合成一个第 8–12 行的摘录。每组占用最早加入的位置，随后依次重新编号。中间有空档的范围仍分开保留。
任一段失效、合并后单段超过 256 行或合集超过 64 KiB 时，所有摘录保持原样。合并后按 `u` 会移除当前最后一段。想保留原编号时用 `0` 导出即可。

`0`、`l` 和 `w` 每次都会核对全部原文。任一段失效时，剪贴板保持不变。可等待文件恢复后按 `i` 复查，或在预览刷新后按 `a` 更新原范围。
例如在文件开头插入一行后，原来的第 42–45 行移到了第 43–46 行。先按 `n`，再按 `l` 或 `w` 复制。每段失效摘录都必须在原文件中按整行唯一匹配，纯空白段不参与迁移。任一段无法定位或两段指向同一范围时，整组合集保持原样。
只想保留仍有效的摘录时，按 `g` 再复制。`g` 也会移除暂时无法读取的摘录，只影响本终端内存里的合集，不修改文件。
合集按终端和前台 Codex 进程隔离。检查、清理和复制合集都不会切换当前预览。

用 `:q` 退出或 `:wq` 保存退出，回到原来的 Codex 会话。插件打开多个分窗时，保存后可用 `:qa` 一起退出。
Codex CLI 0.179.0 会在保存后自动刷新预览。读取路径会短暂切换到路径视图，只有 `y`、`x`、`r`、`l`、`w` 和 `0`–`8` 会写入剪贴板，不会自动粘贴或发送。

运行中的阅读范围从当前 CLI 的启动边界开始，滑轨顶部不会跨回此前的 shell 命令。
Codex 的完整主屏回放可统一设为全局偏好：在 `~/.codex/config.toml` 的 `[tui]` 中设置
`alternate_screen = "never"` 和 `terminal_resize_reflow_max_rows = 0`，恢复时无需额外回放参数。
主屏重绘会替换当前画面，旧输入框和状态栏不会被另存为历史帧。
显式使用备用屏幕的应用保留自身翻页，宿主不显示会跨入 shell 历史的滑轨。

交互式 Codex 主屏中，最近的消息含工具活动或文件引用时，可用「收起活动」阅读对话，
用「原始终端」查看完整输出。直接恢复的会话也会检查前台 Codex 进程。
输入 `/` 打开命令菜单、用 `/model` 选择模型或按 `Ctrl+R` 搜索历史时，
阅读区让出整个画面，方向键和 `Esc` 仍由 Codex 处理。
检测到可见的中英文审批提示、窗口高度不足或画面过长无法完整检查时，Ember 也会显示原始终端。

Block / Chat 中，主屏 CLI 的原生会话沿用连续画布：滚轮平滑移动，
触控板和滑轨保留不足一行的像素位置。`PageUp` / `PageDown` 平滑翻页并保留两行上下文，
翻页键由阅读视口独占，不会同时传给 CLI。上翻阅读时，新输出保留当前阅读位置；
拖动滑轨到底部恢复跟随。备用屏幕应用保留普通翻页键，`Shift+PageUp/PageDown`
仍用于终端历史；`Ctrl` / `Alt` 组合保留给应用和配置的快捷键。

用 `JTERM_AGENT_SCROLLBACK=1` 启动终端可为 Codex 添加 `--no-alt-screen`，
将输出保留在主屏历史中。用户也可以直接传入此参数。
`CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN=0 claude` 可显式使用 Claude 全屏模式。
用 `JTERM_AGENT_SCROLLBACK=0` 启动终端可关闭主屏 CLI 阅读适配及 Claude 的兼容默认值。

全屏 Codex CLI 的滚轮阅读会对已确认平移的正文区域进行短暂平滑过渡，固定提示行和底部输入区保持原位。该效果仅用于本地前台 Codex，保留原始鼠标报告，不产生额外输入。键盘操作、鼠标按下、选择、输入法组合、窗口尺寸变化或无法确认内容平移时会结束过渡。图片覆盖层和减少动态效果模式下不启用。可在配置中设置 `codex_smooth_scroll = false` 关闭。
