# Salsa answer-cache migration report

日期：2026-12-24（基于当前 `salsa` 分支工作树）

## 2026-12-26 接手审计后的修复（在 `eb137e4b` 之后）

- `77b5be44`：CppSnapshot liveness（逐出 rendering 的 handle 不再被当成空 FileView 返回）；34/40 tracked query 去
  `no_eq`（VisibilityWalkResult/Seen/FileNamePostings/LineIndex 增加内容 Eq）；workspace_files/map/cooked map/
  unit closure/override 发布改内容比较（新增 no-op publish 回归测试）；删除按整份词表 intern 的 `NameSetKey` 与
  aggregate tracked query；`CppSnapshot::file` 复用 tracked `line_index`；`inactive_regions::publish` 在 await 前
  释放 snapshot。
- `130193bd`：重复 workspace-id 注册/sequence 查询的零拷贝快路径。
- `733fdc78`：默认 macro 表在 `attach_database` 时发布一次，四个读 query 不再 `put_default_macros`（读路径不写
  Salsa input）；fresh host 的 default-macro input 初始化为 `incomplete()`。
- `f242ca2e`：注册/sequence 已确认变化后直接发布，去掉冗余的 `next != current` 全表比较。
- `8038a09d`：TokensOf/WrittenFile 派生 Eq，`tokens_of`/`written_file` 去 no_eq（no_eq 只剩 5/40：
  parsed_rendering、两个 macro environment、cooked_reading、cooked_readings_state）。
- `f118121f`：snapshot 的 FileProvider map 用 OnceLock 每请求只建一次。
- `8f73d18a`：CookedFile、Readings、MacroCandidate、analysis MacroEnvironment 与 cpp_parser::MacroEnvironment 补 Eq；
  cooked_reading / cooked_readings_state / workspace_macro_environment / macro_environment 去 no_eq。现在
  **39/40** tracked query 参与 backdating，仅 parsed_rendering（CppSyntaxTree 无 Eq）保留 no_eq。
- `467d26ba` / `6a3becfc` / `ff4c02cf` / `3ad47db4` / `6f4500c8` / `47880ad8`：hover 的 snapshot-first 分支，覆盖
  include 目标、属性、模块声明名、模板参数、module import、预处理指令关键字、Doxygen 命令（纯 view/快照输入的那些，
  其余 hover 仍走 snapshot_query Session fallback）。
- `adc1e031`：inlay_hint 的配置关闭（或所有类别 off）由 snapshot 的 ConfigReport 直接回答空列表，不取 Session 锁；
  启用的主体路径仍走 snapshot_query。
- `888faa47`：hover 的 snapshot 分支遇到 Salsa Cancelled（后台 input write）落回 Session 路径，不再把并发写
  变成 hover 的 ContentModified。

- `6a116df8`：`snapshot_database_query` 改为 FnMut 并在 Salsa 因并发 input write 取消 snapshot 时重试（最多 4 次，
  cancel_token 取消不重试），根治偶发 ContentModified。
- `15312bf4`：CppSnapshot::type_at 的第一个真实实现：简单标识符表达式（唯一 Variable 定义 + computed declared type）
  由 snapshot definitions_at 直接给出 ExpressionType；其它表达式仍 Unknown，回退不变。
- `0390f9d4`：type_at 再覆盖纯字面量（整数/浮点/字符/字符串/bool/nullptr，按 token 拼写取类型）；其余表达式仍 Unknown。
- `45412f53`：type_at 覆盖 `this`（scope tree 的 enclosing class → ComputedType::named）；其余表达式仍 Unknown。
- `5923dc6f`：type_at 覆盖 `sizeof`/`alignof`（size_t）；`64f2e5a3`：type_at 支持括号表达式递归内层。
- `34d458d6`：type_at 覆盖一元 `&`（Pointer / Function decay）与简单 Pointer 的 `*`（类 operator*/iterator 仍 Unknown）。
- `50bf0ff6`：type_at 覆盖 cast；`4ffad7f4`：type_at 覆盖 ternary（两支类型相同或 the_widest_of）。
- `53f2a879`：type_at 覆盖内建比较/逻辑（bool）与逗号；`055b2b62`：type_at 覆盖赋值左类型、同类型二元算术（排除指针差、类左 |）。
- `128c8c61`：WorkspaceIdentity 改用 writer-side 工作 maps，`snapshot()` 时一次发布；summary 插入/forget 不再为取
  order/FileId 触发 identity snapshot。4000 首次注册 + 一次 snapshot 从 ~614ms 降到 ~1.6ms。

**仍待办**（详见 docs/salsa-migration-audit.md）：首次 WorkspaceIdentity 注册的 O(N²) 发布模型；W6 其余 host-lock
读方法；W7 的 13 处 snapshot_query（hover/completion/inlay_hint/semantic_token/code_action/diagnostics/
file_context 完全 Session 路径，definition/signatureHelp 仍 fallback）；W8 外层 RwLock。新增的
snapshot-native 语义查询层（CppSnapshot::type_at、classified_names 等）是 W7 剩余项的共同前提。

## 2026-12-27 语义层 trait 打通（新 goal）

- `2fb0e824`：新增 `TypeIndex`（38 个只读查询方法，含 `kind_of`），`ProjectIndex` 一一委托；类型推断 helper 全链路改 `&dyn TypeIndex`。
- `d08e2d0e`：`CppSnapshot` 实现 `TypeIndex`；`CppSnapshot::type_at` 改调完整 `type_of_expression_memoed`（TypeMemo::sharing(view.shapes())，declaring 走 snapshot.view）。
- `1c50cfcc`：`semantic::classified_names_in_family` / `member_kinds` 等改吃 `&dyn TypeIndex`（semantic_token 迁移第一步，predefined-macro 尾部仍待接 snapshot 输入）。
- `3d347073`：session/inlay.rs 的 9 个 helper 改吃 `&dyn TypeIndex`（inlay hint 的底层可跑 snapshot；Session 包装仍未移植）。

此前 `type_at` 的手写局部子集（commit `15312bf4`…`055b2b62`）已被完整引擎取代。

## 剩余工作的量化（当前 HEAD）

`CppSnapshot::type_at` 已能在 snapshot 上回答简单标识符、字面量、`this`、`new`、`sizeof`/`alignof` 和括号递归；
但 `type_of_expression_memoed` / `type_of_expression_inner` / `declared_type` / `member_across_files_with` 及其
helper 仍直接接收 `&ProjectIndex`（全 crate 仍有 218 个 `index: &ProjectIndex` 参数）。完整迁移必须先抽出
`TypeIndex` 风格的只读 trait，并为 `CppSnapshot` 实现全部成员/模板/重载/别名查询；这也是 hover 主体、completion、
inlay 启用路径、semantic_token、code_action、diagnostics、file_context 的共同前提。W6 的 `ProjectIndex` host-lock
读方法和 W8 的外层 `RwLock<Option<Session>>` 尚未动。

## 状态

回答缓存迁移已经完成：`ProjectIndex` 不再持有 macro / visibility / guard / definition / type /
member-list / completion 的 host answer memo。派生答案现在从显式 Salsa inputs 和纯 tracked queries 计算；
同一 revision 下的复用由 Salsa 的 query 缓存负责，不再由 read path 写 input 做手工缓存。

## 已建立的显式输入

- `FileSummaryInput` / `file_summary`：summary 的唯一存储。
- `WorkspaceFilesInput`：有序 summary inputs + sequence + normalized path。
- `WorkspaceFileMapInput`：normalized path -> `FileSummaryInput`。
- `CookedReadingInput` + `WorkspaceCookedMapInput`：cooked reading 按 path / program 发布。
- `CookedReadingsInput`：按 path 发布 `Readings` 状态（on_its_own / in_a_program / last / program_reader），
  `cooked_readings_state` tracked getter 读取；旧的 `ProjectIndex.cooked` map 和 `cooked_bytes` 字段已删除。
- `UnitClosureInput` + `UnitClosuresInput`：模块 unit closure 表。
- `RootMacrosInput` / `DefaultMacrosInput`：每 root 与默认编译宏表。
- `ModuleInterfaceOverridesInput` + `workspace_module_interfaces`：module interface 覆盖与自动推导。
- `source` / `rendering` inputs 继续由 session 发布。

## 纯 tracked query 层

### names / workspace
- per-file `summary_name_postings` / `cooked_name_postings`
- interned `NameKey` / `PathKey` / `ScopeKey` / `NameSetKey`
- `workspace_files_defining_macro` / `workspace_files_defining_any_macro`
- `include_closure` / `workspace_included_by` / `workspace_dependents_of`
- `workspace_every_fact_named`
- `workspace_name_postings` / `workspace_scope_postings` / `workspace_distinct_names`
- `workspace_postings_for_name` / `workspace_postings_for_scope`
- `workspace_symbol_spellings`

### macro evaluator
- `MacroWalkSources` 参数化原 `macro_candidates` 状态机为 `macro_candidates_with`
- `include_visibility_with` / `fact_reach_with`
- `workspace_certain_in_translation_unit`
- `workspace_macro_names_in_force`
- `workspace_macro_state_at`
- `workspace_macro_environment`

### visibility walk
- `workspace_visibility_walk`：同一 evaluator 的 `Collecting::Visibility`，包含
  - include walk 与 guard 条件求值
  - module frontier / unit closure / private-fragment filtering
  - sequence 排序输出
- `WorkspaceFileMapInput`、`ModuleInterfaceOverridesInput`、`UnitClosuresInput` 提供输入。
- `visible_files_with_modules` / `visible_files` / `the_visible_walk` 使用该 query。

## 已删除的 host answer caches

- macro names / macro walk environments / macro states at offsets
- visibility walks (`visibility_walks`, `CachedWalk`, input storage)
- visibility answers (`VisibilityAnswerInput`)
- guard answers (`GuardAnswerInput`, `MAX_GUARD_ANSWERS`)
- answered-guard bundles (`AnsweredGuardsInput`, `install_answered_guards`, semantic pre-collection)
- definition answers (`DefinitionAnswerInput`, `MAX_DEFINITION_ANSWERS`)
- type answers (`TypeAnswerInput`, `MAX_TYPE_ANSWERS`, `type_cache_stats`)
- member lists (`MemberListInput`, `CachedMemberList`, `MAX_CACHED_MEMBER_LISTS`)
- completion snapshots (`CompletionNamesInput`, `CachedCompletionNames`)

对应旧 `put_*` / `forget_*` / manual invalidation / memory accounting 路径已删除或归零。
`definitions()` / `members_of` / `type_of` / `completion_visible_declarations` 现在直接使用下层纯查询
（definition/type/member/completion 的专用高层 tracked query 仍可作为后续性能优化）。

## 仍保留的非-answer 状态（不属于本轮 answer-cache 迁移）

- cooked 预算调度状态：`cooked_budget`、`cooked_order`、`cooked_evictions`、`forgotten_readings`（controller 调度，不是答案缓存）；
- `Session` 外层 `RwLock<Option<Session>>`；
- `synthetic_facts` / `view_paths` request arena；
- `cooking` / controller hand-off queues 与 hit/miss counters。

这些不是答案缓存；cooked readings 的存储已迁到 Salsa input，剩余的是预算/队列调度状态；Session 外层锁仍是后续独立阶段。

## 补充：refinement request 显式结果

- `ProjectIndex::ask_for_refinement` / `take_refinement_asks` / `refinement_asks` Mutex 已删除；
- 新增纯结果方法 `ProjectIndex::refinement_misses(name, visible_from) -> Vec<PathBuf>`；
- `Session::definition` 和 `Session::definitions` 在 `NotDeclaredHere` 后调用
  `refinement_misses`，然后把结果交给现有 `Session::want_refinement`（Session 自己的 queue）；
- pump 不再从 `ProjectIndex` drain refinement requests；
- cpp_ls handler 与 Session 内部可访问 Session 的 definition/kind_of 调用已切到
  `definition_by_name` / `definitions_by_name` / `kind_of_by_name`，继续把 miss 的 `refinement_misses` 显式交给
  `want_refinement`；纯 index/sema 内部调用保持无副作用，不自动 enqueue。

## 补充：WorkspaceIdentityInput（步骤 3 的第一刀）

`ProjectIndex` 的 `order` / `sequence` / `next_sequence` / `file_ids` 已删除；它们作为单一不可变
`WorkspaceIdentity` 发布在 `WorkspaceIdentityInput` 中（`order`、`sequence`、`by_path`/`by_id` FileId 表）。
`file_id_of` / `path_of` / `resolve` / `the_reading_for` / `summaries` 顺序 / memory accounting /
visible_declarations 文件查找全部通过 snapshot 查询读取。写入路径通过 host 的
`register_workspace_file_id` / `assign_workspace_sequence` 发布新值；step 4 的 CppSnapshot 只读请求现在
不再需要 ProjectIndex 的身份 map。

## Step 4 的第一条请求路径：documentSymbol

新增 `CppSnapshot::{file_id_for_path,view_of,view}`（从 published identity + rendering 查询构造 `FileView`）与纯函数
`outline_of_view`。`AnalysisState::query_snapshot` / `snapshot_database_query` 在 compute pool 上用
`CppSnapshot` 执行闭包，不获取 Session 外层读锁。`textDocument/documentSymbol` 优先走 snapshot 路径；
没有已发布 rendering 时回退旧 Session 路径，保证原有按需 cook 语义不变。

## Step 4 扩展：文本类请求

`CppSnapshot` 增加 `file` / `written_file` / `folding_ranges` 和纯函数 `selection_chain_of_view`。
`textDocument/foldingRange` 与 `textDocument/selectionRange` 先走 database snapshot；缺少 published source/rendering
时回退旧的 Session 查询。现有 Session 的 `folding_ranges` / `selection_chain` 保持兼容。

## Step 4 扩展：formatting

新增 `FormatterInput`（publish 于 Session::publish_database_sources）与 `CppSnapshot::formatting_formatter`。
formatting/rangeFormatting 的文本与 formatter 读取优先从 snapshot 获取，缺少 published input 时回退 Session。

## Step 4 扩展：inactiveRegions

`CppSnapshot::inactive_regions` 从发布后的 rendering 读取 exact inactive spans；publisher 优先用同一 snapshot 取
spans 与 text，缺失 rendering 时才回退到原 Session 路径（并保留按需 cook 的 ask 语义）。

## Step 4 扩展：documentLink

新增 `CppSnapshot::summary` / `module_interfaces` 与纯函数 `module_imports_from_snapshot`。documentLink 的
include 与可解析的 module imports 先由 snapshot 回答；当某条 module import 需要 file-system module scanner
才能解析时回退 Session scanner 路径。include 本身完全由 snapshot 的 written tokens + summary 回答。

## Step 4 扩展：workspace/symbol 与 transient snapshot index

新增 `ProjectIndex::from_snapshot`（从 `CppSnapshot` 建一个私有 host snapshot 的 transient index）以及
`CppSnapshot::symbols_matching`。`workspace/symbol` 先在 snapshot index 上搜索并只从 snapshot source 取文件位置；
不能回答时再回退 Session。另修复了 hover 单元测试里长期存在的 owned summary 借用错误以便 `cargo test -p cpp_ls --lib` 能编译。

## Step 4 扩展：type hierarchy

新增 `CppSnapshot::definition_by_name` / `definition_parts` / `all_summaries`（都通过 transient snapshot index）。
`typeHierarchy/supertypes` 和 `subtypes` 先在 snapshot 上完成基类/派生类解析与 item 构造；无结果时回退 Session。
`prepareTypeHierarchy` 仍需 cursor-scoped Session definitions/view。

## Type hierarchy prepare 迁移

新增 `CppSnapshot::definitions_at(view, offset)`：在 transient snapshot index 上运行 `definitions_across_files`，
`declaring` 回调用 snapshot view。`prepareTypeHierarchy` 也改为 snapshot-first，snapshot 不能给出 item 时回退 Session。

## Step 4 扩展：implementation

`textDocument/implementation` 新增 snapshot 版本 definitions_of / implementations_of：使用 snapshot definitions、
all_summaries 与 source 位置；snapshot 不能回答时回退原 Session 实现。

## Step 4 扩展：documentHighlight 局部高亮

`textDocument/documentHighlight` 先由 snapshot view + local_references_of 回答局部变量高亮；只有需要 Session
reference pipeline 的 symbol highlight 才回退原路径。

## Step 4 扩展：code lens anchors

新增 `CodeLensConfigInput` 与 snapshot accessor；`textDocument/codeLens` 的 anchor 列表先由 snapshot view、summary、
source 和 config 回答；resolve（需要 references）仍回退 Session。

## Step 4 扩展：call hierarchy prepare / outgoing

新增 `CppSnapshot::returns_spelling_of` 与 call hierarchy snapshot item/outgoing helpers。prepare 和 outgoingCalls
先走 snapshot；incomingCalls 仍依赖 Session references pipeline，保留旧路径。

## Snapshot read-index 保真度

`CppSnapshot` 现在携带 `default_macros` input；`ProjectIndex::from_snapshot` 用 published default macros 初始化
transient read index 的 macro fallback。新增 `CppSnapshot::with_read_index`，为后续把 index-level helper
（如引用查询、声明 narrowing）接到 snapshot 提供临时借用。

## Step 4 扩展：snapshot 全局符号 references

新增 `name_level_offsets_in_snapshot`：对不在 class 中的全局/自由函数符号，用 snapshot definitions + with_read_index
+ snapshot views 做 name-level reference 搜索；documentHighlight 的符号路径先走它；class-scoped 仍回退 Session
（需要 type_at 类过滤）。

## Step 4 扩展：references 的全局非宏符号

新增 `CppSnapshot::symbol_references_of`，用 Mutex 包裹 snapshot 的 `SnapshotFiles` 实现 `FileProvider`。
references handler 先用 snapshot 的 written token + `files_defining_macro` 排除宏，再对 global/free/非 class
符号用 `definitions_at` + `symbol_references_of` 完整回答；宏与 class-scoped 名称回退 Session。

## Step 4 扩展：incoming call hierarchy（全局/自由函数）

`incomingCalls` 新增 snapshot path：用 `name_level_offsets_in_snapshot` 获取非 class 符号引用，再在 snapshot view
上找 caller item。class-scoped 调用仍回退 Session reference pipeline。

## Step 4 扩展：snapshot type_at 与 class-scoped references

新增 `CppSnapshot::type_at`（typed-expression 基础路径，Unknown 或需要 rendering fallback 返回 None）。references
的 class filter 改用 snapshot `type_at`；`name_level_offsets_in_snapshot` / `places_of_in_snapshot` 现在也支持
class-scoped 非宏符号。documentHighlight 与 incoming call hierarchy 因此也覆盖 class 成员（无法确定 type_at 时回退）。

## Step 4 扩展：typeDefinition

新增 `CppSnapshot::definitions_by_name` 复数查询；`type_definition` 对非 member-access 情况先走 snapshot
`type_at` + 类型名 definitions / locations。member-access（substituted member list）仍回退 Session。

## Step 4 扩展：references 的宏路径

新增 `CppSnapshot::macro_references_at_written`（用 snapshot provider 跑 macro_references）和 snapshot 位置转换。
references handler 对宏也先走 snapshot；有未读/不可读候选文件时返回 None 回退旧 Session，保留原有日志与完整性。

## Step 4 扩展：code lens resolve

`textDocument/codeLens/resolve` 使用 snapshot summary 找 fact，调用 `places_of_in_snapshot` 计算 references，再从
snapshot source 转 Location；未知或 snapshot 无法回答时回退旧 Session pipeline。

## Step 4 扩展：definition（单候选快路径）

新增 `CppSnapshot::header_at`。goto-definition 的 snapshot path 只在非 include、非 module import、非宏、非 doc link、
definitions_at 恰有一个候选且 class narrowing 后仍唯一时返回 Scalar Location；其余回退旧 Session 处理。
这样常见单声明跳转无需取 Session 读锁，复杂 include/宏/重载/header context 路径不变。

## Snapshot workspace status（prepareRename gating）

`WorkspaceStatus`（root + pending）在 update boundary 发布到 host snapshot。`prepareRename` 的 pending 提示改为从
snapshot 读取，不再为了那条提示取 Session 读锁；rename edit 的 pending/root 安全门仍保留，后续迁移。

## Step 4 扩展：prepareRename

新增 `occurrence_at_source`（纯 module/partition 扫描）；prepareRename 先走 snapshot：module 名称、非宏符号的
range/placeholder 都由 snapshot 生成。宏仍回退 Session；真正的 rename edit 仍走旧路径。

## Step 4 扩展：rename symbol edit

rename 的 symbol（含 local）编辑路径迁到 snapshot：snapshot definitions、local references / name_level_offsets、
WorkspaceStatus 的 root/pending 与 snapshot source 位置。module/macro rename 仍回退 Session。

## Step 4 扩展：macro rename

rename 的宏编辑路径也迁到 snapshot：`macro_references_at_written` + snapshot status/root + `MacroReferences::rename`
+ snapshot source positions。module/partition rename 仍保留旧 Session 路径。

## Step 4 扩展：signatureHelp

新增 `CppSnapshot::macro_signature_at` 与 `signatures_at`（snapshot index + snapshot views + snapshot written file
doc comments）。signatureHelp handler 先走 snapshot；pending>0 或空签名回退旧 Session 路径。

## Step 4 扩展：members_of 与 typeDefinition member path

`WorkspaceStatus` 增加 unreal-enabled 标记（publish 于 update boundary）。新增 `CppSnapshot::members_of`：非 unreal
时用 transient snapshot index 跑 members_of + substituted_members。typeDefinition 的 member-access 路径也切到
snapshot；unreal 或无法确定时回退 Session。
