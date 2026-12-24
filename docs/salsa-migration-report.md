# Salsa answer-cache migration report

日期：2026-12-24（基于当前 `salsa` 分支工作树）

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

## 补充：refinement side effect 收敛

`certain_declarations` 与 `definitions_inner` 已不再调用 `ask_for_refinement`；miss 的 refinement 请求通过
`ProjectIndex::note_refinement_miss` 显式记录，由 `definitions` / `kind_of` / `visible_declaration_files` 的
public lookup facade 在 `NotDeclaredHere` 后调用。核心 lookup 查询已无副作用；队列仍属于 controller hand-off，
后续可进一步改成 explicit query result / request 返回值。

## 验证

```text
cargo test --release -p cpp_code_analysis --tests
  cpp_code_analysis --lib: 1095 passed
  integration tests: 1310 passed; 0 failed; 1 ignored

cargo test --release -p cpp_ls --test suite
  150 passed; 0 failed; 1 ignored

cargo check -p cpp_ls
  passed
```

说明：以上包含 cpp_ls suite 的 latency 测试；本轮未重新执行 docs/salsa.md 中提到的真实项目
`cpp_inspect --cook diagnostics` 与 CodeLens probe 基准。
