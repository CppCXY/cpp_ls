# Salsa 迁移审计（salsa 分支，审计时 HEAD `eb137e4b`）

> **接手后的状态（commit `77b5be44`）**：P0 evicted rendering 空 view（liveness set，`CppSnapshot::rendering`
> 对逐出 input 返回 None，bounded 测试加断言）；34/40 tracked query 去掉 no_eq（VisibilityWalkResult/Seen/
> FileNamePostings/LineIndex 增加 Eq），仅 7 个 pass-through/大 view（tokens_of、written_file、parsed_rendering、
> 两个 macro environment、cooked_reading、cooked_readings_state）保留 no_eq；workspace_files/workspace_file_map/
> workspace_cooked_map/unit_closures/module override 发布改为内容比较（不再每次 summary 更新 bump 全局 input
> revision，新增 no-op publish 回归）；`NameSetKey` 及其 aggregate tracked query 删除（不再按整份词表 intern，
> 小 key NameKey/PathKey/ScopeKey 仍为 usize::MAX）；`CppSnapshot::file` 复用 tracked `line_index`；
> `inactive_regions::publish` 在 await 前显式释放 snapshot。
> **后续两批**：`130193bd` 给重复 workspace-id 注册/sequence 查询加零拷贝快路径（首次插入仍走 COW 深拷）；
> `733fdc78` 把默认 macro 表的发布从 4 个读方法里的 `put_default_macros` 移到 `attach_database`（写时一次），
> 并把 fresh host 的默认 macro 输入初始化为 `incomplete()`，读路径不再写 Salsa input。全量 release suite 绿。
> **仍待办**：`WorkspaceIdentity` 首次注册仍 O(N²)；W6 其余 host-lock 读方法（40 处）；W7（13 处
> `snapshot_query`，hover/completion/inlay/semantic_token/code_action/diagnostics/file_context 仍 Session 路径，
> definition/signatureHelp 仍 fallback）；W8 外层 RwLock。其余 P0/P1/P2 见下。

审计范围：`27cd25b4..HEAD` 的 165 个迁移提交（`git merge-base 27cd25b4 HEAD` 实为 `de8d8556`，本分支从那里分叉）。
基线：`cargo test --release -q --workspace --no-fail-fast` 全绿；`cargo fmt --check` 通过。

## 总评

方向正确：一个 workspace 一个 `CppDatabaseHost`/`RootDatabase`，请求拿一个 `CppSnapshot`，tracked query 接收
`&dyn CppDb`；之前那种「请求里再造一个 ProjectIndex/Session host」的 workaround（W2–W5、W9、W10）确实删干净了。
但迁移只完成了「直接能机械化迁移的读路径」：交互核心 hover/completion/inlay/semantic token/diagnostics 仍是
`snapshot_query` 的 Session 读锁路径；W6/W7/W8 都还在。另外我确认了一个真正的正确性 bug 和几处会抵消
Salsa 增量收益的实现问题。

## 做对的

- **单 host 从构造开始**：`AnalysisState::build_session` 把 `Arc<Mutex<CppDatabaseHost>>` 交给
  `Session::open_with_config_file_and_database`；`Session`/`ProjectIndex` 共用同一个 host
  （`session/lifecycle.rs:212-224`），overlay probe `snapshot_reads_see_the_indexed_overlay_workspace` 覆盖了
  summary/identity/visibility/definitions/kind 的可见性。
- **请求只拿一个 Salsa handle**：`AnalysisState::query_snapshot` 在 host mutex 下 `host.snapshot()`，释放 mutex 后才
  运行闭包；`CppSnapshot` 不再 `Clone`；`with_read_index` 0 处，`ProjectIndex::from_snapshot` /
  `CppDatabaseHost::from_snapshot` 已删；旧的 40 处 host-lock 读方法没有在 snapshot 里复活（仍只服务 Session 路径）。
- **取消语义**：`catch_snapshot_cancellation` 只把 `salsa::Cancelled` 转成 `Err(())` → `ContentModified`，
  其它 panic 继续 unwind；不会把取消当空结果。
- **真正的派生量迁走了**：per-file summary/tokens/directives/parsed rendering/line_index、名称 postings、macro
  environment、visibility walk 等有 tracked query；旧 `NameIndex` 和各类 answer memo 缓存删除（文档见
  `docs/salsa-migration-report.md` 前半）。`put_source`/`put_rendering`/summary 更新前做了不变性判断。
- **有边界的输入**：rendering input 每文件一个、最多 32 个 live 值（但见 P0 的 bug）；取消/重入的路径不再走
  `std::sync::Mutex<CppSnapshot>` 之类坏模式。
- **结果面**：snapshot path 覆盖 19 个 handler 目录，其中 17 个已经删掉 Session fallback（call/type hierarchy、
  references、rename、code lens、documentLink、typeDefinition、documentSymbol、formatting、folding、
  documentHighlight、implementation、workspaceSymbol、switch header/source、createModuleInterface 等）。
  测试全绿说明这些迁移没有把已有可见行为改坏。

## 做错 / 没做好

### P0（已复现）：被逐出的 rendering 在 snapshot 里变成「空文本的合法 view」

`CppDatabaseHost::clear_renderings_over_budget`（`db/mod.rs:2052-2069`）超过 32 个 live rendering 时把旧 input 的
值清成 `RenderedCooked::default()`，只删 handle 之外的信息；但 `CppSnapshot::view_of`（`db/mod.rs:180-184`）只做
`parsed_rendering(db, input)` 并 `Some(FileView)`，没有区分「这个 input 被清空了」。于是：

```text
（临时 integration test，已删除）
for id in 0..33: host.put_source(id, "int variable_name_here;"); host.put_rendering(id, "int variable_name_here;")
let snapshot = host.snapshot();
newest len=23  oldest=Some? true  oldest len=Some(0)
```

即对第 1 个文件 `snapshot.view(path)` 返回 `Some(FileView { source: "" })`，调用方不把它当 missing。
snapshot-only 的 `documentSymbol`/`foldingRange`/`selectionRange` 等直接 `snapshot.view(path)?`；它们对这样一份
「空 view」会返回 **Ready 的空 outline/fold 列表**（不是 Missing，也不回退 Session）。只要会话里 cook 过超过 32 个
文件（正常项目必然），再看较早文件的 outline 就可能拿到空答案。这是改造引入的正确性 bug。

修法建议：snapshot 里保留可辨识的 live 状态（`rendering_hashes` 是否含该 id，或 input 增加 `active` 字段），
`view_of`/`rendering` 对被清空的 input 返回 `None`；`view()` 为 None 时由 handler 走「等待 pump/重装」或旧路径。
`db/mod.rs:3617` 的 bounded test 只断言了 `parsed_rendering(..., oldest).source.is_empty()`，没有断言 `view_of`
应为 None，建议补上。

### P1：所有 tracked query 都 `#[salsa::tracked(..., no_eq)]`，backdating 被全局关掉

`db/mod.rs` 41 个 tracked query 全部带 `no_eq`（29×returns(clone)+6×copy+6×ref）。Salsa 0.29 文档明确：
「The `no_eq` option disables this comparison」即禁用 backdating。因此只要依赖的任一 input 发生 revision，
query 就重新执行且**无条件**记为 changed，即使结果与上次逐字节相等也继续向下游传播失效。
迁移目标里的增量收益（改注释/改空白/只改无关声明时不重算下游）目前一点也没有。

这不是孤立的小优化：下面的 pointer-equality 发布让几乎每次编辑都会 bump 一个 workspace 全局 input revision，
两者叠加后等于「任意一个文件编辑 → 全 workspace 的 tracked query 全部重算」。建议先让返回值实现 `Eq`
（大 Arc 结果可包一层按内容比较的 newtype，或 `returns(ref)` + `PartialEq`），再逐个去掉 `no_eq`；用 salsa 的
`Event`/命中计数器或按 revision 的 recompute 计数验证 backdating 真的生效。

### P1：workspace 通用 input 用 pointer equality 判断「没变」，实际上每次都 set

- `publish_workspace_files`（`db/mod.rs:1608-1645`）每次重新 `Arc::new` 三个 Vec，然后 `!Arc::ptr_eq(...)` → 必然
  为真 → 对 `files`/`sequences`/`paths` 三个 input 都 `set_*`。它在每次 `put_file_summary` 后都被调用
  （`index/project/macro_walk.rs:1317-1318`），所以**每个文件摘要更新都会 bump workspace 全局 input 的 revision**，
  即使文件列表完全没变。`workspace_file_map` 比较的是 `Arc::clone(&self.file_summaries)`；`put_file_summary` 用
  `Arc::make_mut` 改过 map 后就是新 Arc → 也每次 set。
- 同理 `refresh_workspace_cooked_map`（`db/mod.rs:1870-1885`）每次新 `Arc<HashMap<...>>` 与旧比较 `ptr_eq` → 必 set；
  `put_unit_closure` 对刚传给它的新 `files` Arc 做 `ptr_eq` → 必 set，并连带整张 `UnitClosuresInput` 重设。
- Salsa 的 input setter **无条件** `data.revisions[field] = current_revision()`（salsa-0.29.0 `src/input.rs:202`），
  不会因为值相等就跳过。
- 这些 input 被 `workspace_visibility_walk`、`workspace_*_postings`、`workspace_symbol_spellings` 等每个 workspace
  级 query 读取，所以这就是「每次编辑全量重算」的直接来源。要么用内容比较/摘要 hash 再 set（小 Vec 内容比较成本
  远低于全量重算），要么把文件列表拆成可增删的稳定 per-entry input + 一个只含路径序号的轻量 input。

### P1：interned key 永不过期，加上按整份词表 intern 的 `NameSetKey`，长会话内存只增不减

`NameKey`/`PathKey`/`ScopeKey`/`NameSetKey` 都写 `revisions = usize::MAX`（`db/mod.rs:2293-2315`）。Salsa 源码：
`revisions = usize::MAX disables reclamation`。其中 `NameSetKey { names: Arc<Vec<String>> }` 的键是**整份词汇表**：
`ProjectIndex::files_defining_any_macro`（`macro_walk.rs:2169-2171`）每次把本次 drain 提到的所有词装成新 Vec 再
`NameSetKey::new`。词表随编辑变化 → 新 interned 值 → 其 Vec<String> 永不回收；这是编辑循环里的稳态泄漏。
`NameKey`/`PathKey`/`ScopeKey` 也会随 workspace 曾出现过的每个名字/路径累积（量小但同样无界）。
建议：不要 intern 大对象；用持久 `#[salsa::input]` handle + 原地 set 新词表（或按 hash 键控的缓存并定期清空），
或恢复默认 `revisions` 让 Salsa GC interned 值（先确认没有外部 handle 被长期保存）。

### P2：`CppSnapshot::file` 每次重新 `LineIndex::parse`，绕开了已 tracked 的 `line_index`

`db/mod.rs:191-201`：

```rust
let text = Arc::clone(input.text(self.db()));
Some(VfsFile { ..., line_index: Arc::new(LineIndex::parse(&text)), ... })
```

而同文件已有 `#[salsa::tracked] line_index(db, source)`（`db/mod.rs:3318`，`tokens_of` 已用它）。全仓
`snapshot.file(...)` 有 37 处调用，references 等按结果/文件循环调用（如
`handlers/references/mod.rs:106-108`、`:189-195`），每个文件都 O(file 大小) 重建 line index，且同一请求内重复。
这是把原来 VFS 缓存里的 line index 退化成了每结果一次的全量扫描。应让 `file()` / `written_file()` 复用
`line_index(db, input)` 的结果（构造 VfsFile 只 clone Arc）。

### P2：`WorkspaceIdentity` 的发布是 copy-on-write 深拷贝，N 个文件 O(N²)

`register_workspace_file_id`（`db/mod.rs:1747-1758`）和 `assign_workspace_sequence`（`:1792-1803`）都对
`current`（与 input 共享的 Arc）做 `let mut next = (*current).clone();` 后走 `WorkspaceIdentity::register_file_id` /
`assign_sequence` 中的 `Arc::make_mut(...)`（`:2505-2531`）。由于旧 Arc 仍被 input 持有，`make_mut` 每次都会深拷贝
整张 `by_path`/`by_id`/`sequence` map，再 `next != *current` 做 O(N) 比较。`Session::load`/`edit.rs` 每个新文件都
调 `register_file_id`（`session/indexing.rs:181` 等），所以索引 N 个文件的成本是 O(N²) 次 map 节点拷贝；几百个
文件以上就会在启动/首次索引里显现。建议身份表用普通 HashMap 在 writer 侧增量维护、只在少量关键点发布（或使用
`Arc<Mutex<...>>` 内部可变指针但需 Salsa 只比较 revision 的共享值），不要每个文件 clone 后 set 一个新快照。

### P1（进度）：W6/W7/W8 全在，核心交互读路径仍走旧 Session 读锁

代码计数（HEAD）：

- **W8**：`AnalysisState.inner: Arc<RwLock<Option<Session<DiskFiles>>>>` 仍在（`context/analysis_state.rs:127`）。
- **W6**：`ProjectIndex.database: Arc<std::sync::Mutex<db::CppDatabaseHost>>`（`index/project/mod.rs:376`）仍同时
  是 controller 与 query facade；`database.lock()` 读方法 40 处 `macro_walk.rs`、2 处 `session/views.rs`、
  1 处 `session/header_context.rs`。`pure_visibility_walk` 的读路径仍调用 `host.put_default_macros`（今天靠值相等
  才不写；只要 macros 变了，读请求仍会写 Salsa input，违反「queries never mutate inputs」并可能卡写者）。
- **W7**：生产代码还有 13 处 `snapshot_query(...)`（9 个 handler 文件 + `context/diagnostics.rs` 2 处）。
  完全没有 snapshot 路径的是 **hover、completion、inlay_hint、semantic_token、code_action、
  diagnostic/document_diagnostic、file_context**；`definition` 与 `signatureHelp` 只是 snapshot-first，各剩 1 处
  Session fallback（重载排序 / 签名推断）。hover/completion/diagnostics/inlay 正是最常打的交互请求，它们此刻
  仍是旧路径，所以这次迁移的收益目前只覆盖了「结构类」请求。
- 因此 `docs/salsa-redesign-review.md` 的结论依然成立：「直到 step 5 … 不得声称迁移完成」。文档内部也有失配
  （`docs/salsa.md:293-297` 还写着旧的「not acceptable design」段落，最新的 header-context/config/signature
  commits 未进 migration report）；建议迁移状态只保留一个表，否则下一轮会被过期文档误导。

### 风险（未复现死锁）：`inactive_regions::publish` 把 `CppSnapshot` 持有跨过 await

`handlers/inactive_regions/mod.rs:83-115`：`let snapshot = context.analysis().database_snapshot();`，读完
`exact_spans`/`text` 后并没有 `drop(snapshot)`，绑定一直活到函数末尾，中间 await
`workspace_manager().lock().await` 与 `when_caught_up(...).await`。Salsa 的规则是「clone 阻止 input write 直到
drop」；这里把 write-blocking handle 交给了多个 await point。即使当前 tests 全绿，只要另一任务在这段时间
持有相关锁并尝试写 input（例如 Session 读路径 `put_default_macros` 的写），就有互等的可能。至少应在
`let (exact_spans, text) = read(&snapshot)...` 后显式 `drop(snapshot)`，再把后面的锁/await 执行。

## 验证/重建建议优先级

1. P0 evicted rendering：给 `view_of` 加 active 检查 + Bounded 测试断言 `oldest.is_none()`；给 documentSymbol
   等 snapshot-only handler 加「33 个 rendering 后看第 1 个」的端到端回归。
2. 去掉 no_eq + 修 pointer-equality 发布；加一个「改注释不重算 workspace_visibility_walk」的计数测试，作为
   下一步性能声明的门槛。
3. `NameSetKey` 等 interned key 的回收；`snapshot.file` 换 `line_index` query；身份表 O(N²)。
4. W6/W7/W8 的剩余项按 redesign review 的顺序收：hover/completion/inlay/semantic token/diagnostics 先有
   snapshot-native 语义查询，再删 `snapshot_query` 与 `RwLock`。

（审计用的临时 `crates/cpp_code_analysis/tests/salsa_evict_probe.rs` 已删除，工作树保持干净。）
