# CBOR Diagnoser 开发文档

面向开发与维护的实现细节、注意事项、验证记录与后续计划。使用者视角的功能说明见根目录 [README](../README.md)。

## 架构与项目结构

```text
cbor-diagnoser/
├─ Cargo.toml                          # workspace（cbor-diagnoser-core + cbor-diagnoser）
├─ crates/
│  ├─ cbor-diagnoser-core/             # 纯 Rust 内核，不依赖 UI
│  │  └─ src/
│  │     ├─ lib.rs                     # 打开、CDN 展开、项级保留、原子保存、边界扫描、实时诊断定位
│  │     ├─ cdn_format.rs              # 顶层元素分隔方式（逗号/空行）的识别与间隙重写
│  │     ├─ cdn_syntax.rs              # CDN 容错词法器、折叠候选与字符串/注释区间
│  │     └─ compress.rs                # .gz / .zst 压缩容器的检测、解压与压缩（64 MiB 解压上限）
│  └─ cbor-diagnoser/                  # GPUI Kit 桌面端
│     ├─ build.rs                      # Windows：编译 assets/app.rc 并链接进 exe
│     ├─ assets/
│     │  ├─ icon.svg                   # 图标设计源（256 视图框）
│     │  ├─ icon.png                   # 256px PNG（页头徽标，编译时嵌入二进制）
│     │  ├─ icon.ico                   # 9 尺寸 ICO（exe 图标资源）
│     │  └─ app.rc                     # 图标（ID 1）+ VERSIONINFO
│     └─ src/
│        ├─ main.rs                    # 应用初始化、窗口、快捷键、语言配置注册
│        ├─ app.rs                     # 界面、文件对话框、状态与回调
│        └─ cdn_highlighter.rs         # InputHighlighter 适配层（着色/折叠/上下文）
├─ tools/make_icon.py                  # 图标光栅化与 ICO/PNG 生成（纯 Python 标准库）
├─ samples/
│  ├─ demo.cbor-seq                    # 5 个顶层项，含不定长数组与嵌套结构
│  ├─ demo.cbor-seq.gz                 # 同一序列的 gzip 压缩版本
│  ├─ demo.cbor-seq.zst                # 同一序列的 zstandard 压缩版本
│  └─ noncanonical.cbor-seq            # 非最短整数 10、float32 1.0、不定长数组
├─ docs/
│  ├─ DEVELOPMENT.md                   # 本文档
│  ├─ icon.png                         # README 用图标副本
│  └─ screenshot.png
└─ README.md
```

关键依赖：

- `gpui-kit 1.2.0`（`gpui-pre`、`component`、`assets`，默认未启用 `x11` / `web-threads`）
- `cbor2 1.3.2`（`cdn-parse` 特性：CDN 解析、首选编码、漂亮打印）
- `rfd 0.18`（原生打开 / 保存对话框）
- `embed-resource 3`（仅构建期；已在依赖图中，随 gpui 的 `windows-manifest` 特性引入）
- `flate2 1`（gzip 编解码，纯 Rust 后端 miniz_oxide）
- `zstd 0.13`（zstandard 编解码；zstd-sys 用 `cc` 编译 C 源码，Windows 上由 VS Build Tools 提供 `cl.exe`）
- dev-dependency：`gpui-kit 1.2.0`（追加 `test-support` 特性）——headless 测试窗口与拖放事件注入，仅 `cargo test` 时编译

## 高亮与折叠的实现

- 词法器在 `crates/cbor-diagnoser-core/src/cdn_syntax.rs`，不理解完整语法、永不报错：未闭合的字符串/注释、孤立的 `/`、不配对的括号只会让对应片段退回普通文本，不会影响其余部分。支持 CDN 的 `#`、`//`、`/* */`、`/ /` 注释，`"..."`、`'...'`、反引号原始字符串（1–8 个反引号），`h'..'`、`b64'..'`、`dt`、`ip`、`simple(..)` 等扩展前缀，`<<...>>` 嵌入 CBOR，`_`、`_0`… 编码指示器，十进制/十六进制/八进制/二进制整数与浮点、`Infinity`/`-Infinity`/`NaN`，`true`/`false`/`null`/`undefined`，以及 `N(...)` 标签号。
- 字符串字面量后紧跟 `:`（允许空格）时按“键名”着色；字符串内的转义序列单独着色。
- 主题映射：注释 `comment`，字符串 `string`，转义 `string.escape`，键名 `property`，数字 `number`，标签 `tag`，布尔 `boolean`，常量 `constant`，扩展前缀 `function`，指示器 `attribute`，括号 `punctuation.bracket`、分隔符 `punctuation.delimiter`。默认主题未定义标点色，此时回退到主题的 `muted_foreground`。
- 适配层在 `crates/cbor-diagnoser/src/cdn_highlighter.rs`，实现 `InputHighlighter`：`styles`（着色）、`fold_ranges`（折叠候选）、`syntax_contexts`（向编辑器报告字符串/注释区间，用于括号匹配与自动闭合）。每次编辑整篇重新扫描（线性扫描，32 MiB 上限内足够快），首帧加载、单次编辑、批量编辑（多光标）与撤销/重做路径均已接入。

## 无损写回的实现细节

`Document::prepare_save` 先把整段 CDN 编译成 CBOR 序列，再按顶层项切分；用“原始项显示文本的规范编码”作为匹配键，把新序列中的项映射回旧原始字节；匹配不到的项使用新编码。相同规范编码的重复项按出现顺序配对；如果重排了“字节编码不同但 CDN 文本相同”的重复项，可能配对到另一份原始字节，这是初版的已知边界。

## 压缩容器的实现细节

容器只按文件名后缀识别（`compress.rs` 的 `Compression::detect`），不嗅探内容；`Document.bytes` 恒为解压后的 CBOR 序列，容器在 `open` / `save_document` 的磁盘 I/O 边界上加/取。外部修改检查比较**解压后的 CBOR 字节**而不是容器字节——重新压缩不是字节级确定的（时间戳、实现、级别都不同），但容器内的 CBOR 序列是确定的；磁盘容器解不开（损坏）时保存也按外部修改中止，避免覆盖坏文件。解压用 `Read::take` 限制在 64 MiB 上限内，防 zip bomb。压缩级别固定：gzip 6、zstd 默认 3；压缩文件每次保存都会整体重新压缩（`SaveReport.bytes_written` 是写盘的容器大小，`uncompressed_bytes` 保留 CBOR 字节数）。

## 实现注意事项

> 对话框实现注意：打开 / 另存为使用 `rfd::AsyncFileDialog` 并在 GPUI 任务中 `await`，**不要**在点击回调里同步调用阻塞版 `rfd::FileDialog`——它会在 UI 线程上跑嵌套 Win32 消息循环，在 `App` 仍被输入分发可变借用时泵出编辑器光标闪烁定时器等回调，触发 `RefCell already borrowed` panic。

> 高亮接入注意：`EditorState` 需先 `.language("cbor-cdn")` 再 `set_highlighter_factory(...)`，并开启 `.folding(true)` 与 `.auto_close(true)`；括号配对与自动闭合规则在 `main.rs` 里通过 `set_language_config("cbor-cdn", ...)` 注册。`styles(range, resolver)` 必须返回有序、不重叠、恰好覆盖 `range` 的区间（空隙用 `HighlightStyle::default()`），否则绘制会错位。

> 自动换行与分隔方式注意：`soft_wrap` 的默认值是 `true`（构建器与 `EditorState` 均如此），所以视图字段与 `.soft_wrap(...)` 都显式写成 `true`；切换调用 `EditorState::set_soft_wrap(wrap, window, cx)`，由编辑器重新计算折行宽度并保持水平滚动位置归零。`WindowOptions::window_min_size` 只在建窗时传入，GPUI 的 Windows 后端在 `WM_GETMINMAXINFO` 中按 DPI 缩放后钳制窗口尺寸。
> 状态栏两个条目（`status-soft-wrap`、`status-separator`）都用 `Button::xsmall()` + `ButtonCustomVariant::new(cx).foreground(muted_foreground).hover(muted).active(border)`：静息透明无底色、悬停 `muted` 底，开/关不做样式差异；`DropdownMenu::dropdown_menu_with_anchor(Anchor::BottomRight, …)` 是 Popover 语义（弹层在触发元素上方、右对齐），菜单项用 `PopupMenuItem::new(label).checked(..).on_click(..)`，选中项左侧显示 ✓、点击后自动关闭。另注：`IconName::TextWrap` 在本项目资源里不渲染字形（旧页头按钮里就一直缺图标），因此状态条目只用文字。
> 分隔方式重写注意：`InputBaseState::replace_ranges` 走 `replace_text_in_ranges`，会为每个 edit range 生成一个光标（多光标），调用后必须用 `state.set_selected_range(caret..caret, cx)` 把光标收回到唯一位置；`map_caret_offset` 按升序对账编辑偏移，光标落在被替换的间隙内时落到新间隙末尾。`replace_ranges` 会触发 `InputEvent::Change`，因此未保存标记与诊断重排会自动跟进；重写前已用 `cbor2` 校验整篇 CDN，改完后的风格由后台 `top_level_separator_style` 回写视图状态，保证菜单勾选与文本一致。

> 拖拽打开注意：GPUI 的 Windows 后端把 OLE `IDropTarget` 回调翻译成 `PlatformInput::FileDrop` 事件——`Entered` 会设置 `cx.active_drag` 并被改写成按住左键的合成 MouseMove，`Submit` 改写成合成 MouseUp（`on_drop` 在冒泡阶段要求 `active_drag` 存在且 `hitbox.is_hovered(window)`），`Exited` 清掉拖拽状态。因此“拖拽悬停”遮罩用 root 上的 `on_mouse_move`（读 `cx.has_active_drag()`）+ `on_file_drop_exit` 驱动，遮罩层刻意不带 id/hover/listener，避免抢走 hover 命中。原生对话框打开期间（`dialog_in_flight`）忽略 drop，避免与对话框结果竞争。另外 `Hitbox::is_hovered` 在键盘输入模态下恒为 `false`，而 `FileDrop` 事件不改写输入模态（合成鼠标事件是在模态判定之后生成的），headless 测试里先发键盘事件再注入 drop 会丢失 drop——测试里在键盘输入后补一个普通 MouseMove 恢复模态即可；真实使用中拖拽本身就是鼠标操作，不受影响。测试需要 `gpui-kit` 的 `test-support` dev-dependency（间接引入 gpui `test-support` + proptest）。

> 启动参数注意：直接以无法打开/解析的路径启动时，不能在 `AppView::new` 里同步调用通知（此时组件 Root 尚未挂载）——会 panic；需改为 `window.defer` 延迟推送通知，状态栏立即显示错误、通知在首帧后出现。

## 已做的验证

- `cargo test -p cbor-diagnoser-core`：**42 个测试全部通过**。其中 14 个覆盖 CDN 展开、序列拆分、显式编码指示器、项级字节保留、错误行列定位、空白序列、原子写回、外部修改检测、实时诊断定位（合法/空白、token 定位、EOF 回退、CJK 字符列）与两个示例文件的逐字节往返；16 个覆盖 `cdn_syntax` 的词法分类与折叠规则（美化映射、标签/指示器/常量、嵌套折叠、闭合行有代码时保留、单/双行不折叠、字符串与注释内括号忽略、转义拆分、无空格键名、未闭合字符串/块注释、反引号原始字符串跨行、嵌入 CBOR 折叠、各进制数字、上下文区间裁剪、不配平与乱码输入不 panic）；7 个覆盖 `cdn_format` 的顶层分隔识别与重写（默认文本识别后不变、四种逗号/空行组合文本且重新编码字节恒等、嵌套与多行项不动、标签/扩展/指示器/各类字面量的项边界、单行空格分隔项拆开、间隙注释保留与重排、空白/单项/无效输入）；5 个覆盖压缩容器（`compress.rs`）：后缀到容器的映射（含 `.gzip` / `.zstd` / 大写 / 多重后缀）、gzip 与 zstd 的打开-编辑-写回往返（容器真实落盘、解压后携带修改、再次打开保存全部项按原始字节保留）、损坏容器拒绝并给出中文解压报错、另存为换后缀换容器（`.gz`→`.zst`→去掉后缀写明文）、打开期间容器被外部改写时保存中止且不覆盖外来内容。
- `cargo test -p cbor-diagnoser`：**14 个测试全部通过**。5 个覆盖 `cdn_highlighter`（`styles` 返回区间有序、不重叠且恰好覆盖请求范围（含切过 token 的区间、空区间、超出已扫描文本的区间），`TokenKind` 到语义色的映射与回退色，核心折叠到编辑器 `FoldRange` 的转换，`syntax_contexts` 只报告字符串/注释）；9 个覆盖拖拽打开——4 个单元测试覆盖拖放条目挑选（单文件、文件夹+文件混合时首个非文件夹条目胜出并回报总数、只拖入文件夹被拒绝、空拖放被拒绝），5 个 GPUI headless 集成测试把平台 `FileDropEvent`（`Entered` / `Submit` / `Exited`）注入测试窗口走真实事件链路：悬停时显示遮罩、离开时隐藏且不打开任何文件、松开像“打开”按钮一样载入文件（标题、状态栏、编辑器文本、未保存标记齐全）、多条目拖入只打开第一个文件并在状态栏说明、只拖入文件夹不改动文档并报错、有未保存修改时先弹确认框且文本保留到确认为止。
- `cargo build -p cbor-diagnoser`：不带 `-j 1` 编译通过（增量约 8–15 秒；独立 `CARGO_TARGET_DIR` 下全量编译约 6 分 30 秒），无警告。
- 图标与品牌（Windows）：
  - `tools/make_icon.py` 生成 16/20/24/32/40/48/64/128/256 共 9 个尺寸（≤32 px 改用加粗镜框 + 实心瞳孔，避免方括号在小尺寸糊成一团），写入带透明通道的 PNG 与 ICO（≤128 用 32 位 BMP，256 用 PNG 压缩项）。
  - 对编译出的 `cbor-diagnoser.exe` 用 `ExtractIconExW`（图标组数量 = 1）与 `PrivateExtractIconsW` 逐尺寸提取：9 个尺寸全部命中，提取结果与生成器渲染逐像素比对 **0 差异**（16/24/32/48/256 实测）。
  - `(Get-Item exe).VersionInfo` 读出 `ProductName=CBOR Diagnoser`、`FileDescription=CBOR Diagnoser`、`FileVersion=0.1.0`、`OriginalFilename=cbor-diagnoser.exe`。
  - 启动应用打开 `samples/demo.cbor-seq`：窗口标题为 `demo.cbor-seq — CBOR Diagnoser`；窗口类 `Zed::Window` 的 `GCLP_HICON` 非 0（即 GPUI 成功从 exe 资源 ID 1 加载图标）；截图确认原生标题栏图标、页头图标与新标题；点击第 1 行折叠箭头仍可正常折叠。
- 图形界面冒烟（Windows，`PrintWindow` 截图 + `PostMessage` 注入鼠标/字符消息）：
  - 打开 `samples/demo.cbor-seq`：编辑区出现绿（字符串）、蓝（数字/标签）、红（布尔）、橄榄（编码指示器）等语法着色像素；gutter 在第 1、5、12、22 行出现折叠箭头；光标位于第 1 行 `{` 时与第 10 行 `}` 同时出现配对高亮框。
  - 点击第 1 行箭头：第 2–10 行（含闭合 `}` 行）被隐藏，下一可见行号跳到 11，行号 1 右侧出现 `⋯` 胶囊，胶囊右侧无任何文字像素；点击胶囊后画面与折叠前逐像素一致（颜色计数完全相同），应用存活。
  - 编辑路径：在文首输入 `a` 后状态栏变为“已修改”、着色随文本变化；退格删除后编辑区与初始画面逐像素一致（仅状态栏文字不同，状态回到“与磁盘一致”）；在行尾输入 `[` 自动补全为 `[]` 且光标居中；在 `"demo"` 字符串内输入 `[` 只插入 `[`，不触发自动闭合（证明 `syntax_contexts` 生效）。全程无 panic。
  - 原生对话框：打开 / 另存为弹出系统对话框（`#32770`，owner 为主窗口，对话框期间主窗口禁用），关闭后应用正常；在打开对话框中选择另一文件后窗口标题与内容切换；stderr 为空。
- 窗口最小尺寸与自动换行（Windows 150% DPI，`SetWindowPos` + `PrintWindow` 截图）：
  - 以 360×260、720×200 的尺寸请求缩放，窗口实际尺寸均被钳制到 720×480 逻辑像素（物理 1102×776），无法再缩小。
  - 在 720×480 下：页头标题、副标题与三个按钮（打开 / 另存为 / 保存）完整显示；路径栏与状态栏单行显示（右下角为“Ln, Col · UTF-8 · CDN”加“分隔：空行”与“自动换行：开”两个条目）；编辑区完整可用，编辑区外框左、右各 16 px、上、下各 12 px 留白对称；折叠/展开箭头与 `⋯` 胶囊在该尺寸下仍正常工作。
  - 用一份含长行的 CBOR 示例（`h'...'` 字节串与长字符串同一行）：默认开启换行时第 3、4 行在编辑区宽度处折为多行且行号不变；点击右下角状态栏的“自动换行：开”条目后变为单行横向裁切，条目文字变为“自动换行：关”，样式与开启时没有差异（截图像素对比仅文字不同）；再点一次恢复换行；`Alt+Z` 亦可切换。切换不改文本，窗口标题保持无未保存标记。
- 右键菜单（Windows 150% DPI，`PostMessage` 右键 + 屏幕抓取 `#32768` 弹出菜单）：菜单抓取结果为 剪切 / 复制 / 粘贴 / 全选 四项，均为中文，无“跳转到定义”“显示代码操作”；无选区右键时剪切/复制置灰、粘贴与全选可用；先拖选文本后在选区内右键，剪切与复制变为可用（菜单构建时实时读取 `context_menu_capabilities()`）。
- 实时诊断（Windows 150% DPI，`PostMessage` 点击/按键 + `PrintWindow` 截图）：打开 demo 后在第 3 行 `"name": "demo",` 末尾再输入一个逗号，约 300 ms 后第二个逗号出现红色波浪线，状态栏变红显示 `CDN 错误（第 3 行，第 18 列）：CDN 语法错误：无法解析此处的文本 · 修正后才能保存`、标题/徽标显示未保存；鼠标移到波浪线上弹出诊断气泡 `CDN 语法错误：无法解析此处的文本`；退格删掉多余逗号后波浪线、气泡与错误状态均消失，状态栏恢复绿色 `与磁盘一致 · 5 项 · 100 字节`。
- 状态栏条目与顶层元素分隔方式（Windows 150% DPI，1000×640 逻辑窗口，`PostMessage` 点击/悬停/字符 + `PrintWindow` 截图）：打开 demo 后右下角为“分隔：空行”与“自动换行：开”两个 `muted_foreground` 纯文字条目，静息时均无底色；点击“分隔：空行”在其上方右对齐弹出菜单“有逗号 / ✓没逗号 / ─ / ✓有空行 / 没空行”；选“有逗号”后第 10 行 `},`、第 16 行 `],` 等顶层项之间补上逗号，条目变为“分隔：逗号+空行”、徽标“未保存修改”，重开菜单为 ✓有逗号 ✓有空行；再选“没空行”得到 `},` 后直接接下一项（“分隔：逗号”），再选“没逗号”得到 `}` 换行后直接接下一项（“分隔：无”），每一步光标仍停在 `Ln 1, Col 1`（修复了 `replace_ranges` 为每个替换段生成一个光标导致光标跑位的问题）；保存显示“已写回 · 5 项（保留原始字节 5 项，重新编码 0 项）· 100 字节”，确认分隔调整不改变 CBOR 字节。文本末尾输入 `x` 使 CDN 非法后再选“有逗号”：弹出通知“无法调整分隔方式 / CDN 错误（第 1 行，第 2 列）：CDN 语法错误：无法解析此处的文本 · 修正后才能调整分隔方式”，文本未变、`x` 上仍为波浪线、状态栏红字。
- 拖拽打开：
  - 真实 OLE 拖拽（`DoDragDrop` + `CF_HDROP` 数据对象）在开发时的验证环境里无法模拟——验证脚本不能移动系统光标，OLE 循环收不到 `DragOver` 就不会进入目标窗口——因此端到端行为由 5 个 GPUI headless 集成测试覆盖（见上文 `cargo test -p cbor-diagnoser` 条目）：它们把 Windows 后端产生的同类 `PlatformInput::FileDrop` 事件直接注入测试窗口，走的就是真实应用注册的 `on_drop` / `on_mouse_move` / `on_file_drop_exit` 监听器与遮罩渲染。
  - GUI 冒烟：启动应用打开 `samples/demo.cbor-seq`，界面正常渲染、状态栏正常、无残留遮罩。
- 压缩容器（Windows 150% DPI，启动参数 + `PrintWindow` 截图）：启动参数打开 `samples/demo.cbor-seq.gz` 与 `samples/demo.cbor-seq.zst`，窗口标题分别为 `demo.cbor-seq.gz — CBOR Diagnoser` / `demo.cbor-seq.zst — …`；页头徽标显示 `100 字节 · Gzip` / `100 字节 · Zstandard`，状态栏显示 `已打开 · 5 个顶层数据项 · 100 字节 · Gzip（Zstandard）· 未修改项将按原始字节写回`；内容渲染与明文打开一致。保存路径由 5 个内核单测覆盖（见上文 `cargo test -p cbor-diagnoser-core` 条目）。

尚未自动化验证：`Ctrl+O` / `Ctrl+S` 系统级键盘事件、外部程序同时改动文件时的界面提示（内核层已测试）。

## 后续建议

1. **诊断增强**：目前只报告解析器给出的第一个错误；可改为一次列出全部错误、在状态栏诊断区点击跳转到出错位置，折叠块内出错时自动展开或给出提示。
2. **折叠增强**：支持按键折叠/展开（全部折叠、按层级折叠）、记住折叠状态。
3. **字节与结构视图**：右侧检查器显示当前顶层项的 Hex、编码宽度、原始/重编码字节对比；序列树支持逐项定位。
4. **大文件架构**：内核改为按字节偏移扫描的索引表，只解码视口内条目；前端虚拟化列表；保存走后台任务与进度反馈。
5. **应用体验**：最近文件、关闭窗口时的未保存确认、主题切换、记住自动换行/折叠/分隔方式等视图偏好、安装包（图标已嵌入 Windows exe；macOS `.icns` 与 Linux 桌面条目可复用 `icon.png`，待打包方案确定后再补）。
