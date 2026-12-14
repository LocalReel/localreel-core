# Android 体验包契约 v1

`localreel.experience/v1` · 2026-12-13 · 本文是服务端、CLI 与 Android 宿主共用的唯一契约。三端各自带一份副本，靠摘要校验保持一致；运行时不跨仓库读文件。

## 1. 它是什么，不是什么

体验包是**可签名、可版本化的声明式包**：一个 zip，根目录放 `manifest.json`（身份、兼容范围、能力、权限、依赖、资源摘要）和入口文档 `experience.json`（页面树、导航、手势、策略、个人与设置入口）。包内**没有**脚本、APK、DEX、原生库或 WebView。手机用一套通用节点解释器渲染它。

因此"装一个第三方体验"等于换一组节点树和贡献点，而不是执行别人的代码。

## 2. 版本与兼容

| 项目 | 值 |
|---|---|
| 包 schema | `localreel.experience/v1` |
| 文档 API | `api: 1` |
| 宿主 API（本实现） | `1.0.0` |
| 目标平台 | `android`（`ios` 为保留值） |
| 宿主版本范围 | `host.min` ≤ 宿主 <（含）`host.max`，闭区间 |

- 包声明 `host.min`/`host.max`。宿主不在范围内 → `host_incompatible`，在安装前的详情页就拒绝，不进入半装状态。
- `schema` 或 `api` 不认识 → `schema_unsupported`。不做"尽力而为"的解释。
- 包的 `version` 是 `major.minor.patch[-tag]`。依赖与套装成员用同一语法。
- 范围语法：`>=1.0.0 <2.0.0`、`^1.2.3`、`~1.2.3`、`1.2.3`、`*`。不支持 `||`、`x`、`+build`。

版本兼容表（本实现）：

| 宿主 | 接受 | 拒绝 |
|---|---|---|
| 1.0.x | `host.min ≤ 1.0.x ≤ host.max` | 范围外、`api != 1` |
| 未来 2.x | 同规则 | 未实现，读到 `schema` 相同但 `api: 2` 时报 `schema_unsupported` |

## 3. 包结构

```text
demo.lrexp (zip)
├── manifest.json          必需，≤96 KiB
├── experience.json        必需（bundle 也带一个空文档）
└── assets/…               可选，必须在 resources 中逐个声明
```

- 条目名必须是干净相对路径：`/` 分隔、无 `\`、无 `..`、无盘符、无冒号；符号链接一律拒绝（`unsafe_entry`）。
- 条目数 ≤ 2048，解压总量 ≤ 64 MiB，包体 ≤ 32 MiB。
- 每个被声明的资源必须**逐字节**匹配 `bytes` 与 `sha256`（`bytes_mismatch` / `resource_digest_mismatch`）。
- 包整体摘要由服务端在发布时计算，写进**外层目录清单**，不写在包内（避免自引用）。

## 4. `manifest.json`

```json
{
  "schema": "localreel.experience/v1",
  "id": "lr.official.immersive",
  "version": "1.0.0",
  "kind": "experience",
  "platforms": ["android"],
  "host": { "min": "1.0.0", "max": "2.0.0" },
  "name": { "en": "Immersive playback", "zh": "沉浸播放" },
  "description": { "en": "…", "zh": "…" },
  "publisher": "LocalReel",
  "license": "Apache-2.0",
  "capabilities": ["media.read", "library.browse", "playback.prepare", "state.write", "discovery.read"],
  "permissions": ["history.record"],
  "requires": [{ "id": "lr.official.episodes", "range": "^1.0.0" }],
  "conflicts": [],
  "entry": "experience.json",
  "icon": "assets/icon.svg",
  "resources": [
    { "path": "experience.json", "bytes": 1234, "sha256": "…64 hex…" },
    { "path": "assets/icon.svg", "bytes": 512, "sha256": "…64 hex…" }
  ]
}
```

| 字段 | 必需 | 规则 |
|---|---|---|
| `id` | 是 | 3–64 字符，必须带命名空间（至少一个 `.`），段内小写字母/数字/`-`，段首必须字母或数字 |
| `version` | 是 | `major.minor.patch[-tag]` |
| `kind` | 是 | `experience` \| `bundle` |
| `platforms` | 是 | 非空数组，值 `android`/`ios`，不重复 |
| `host` | 是 | `min`/`max` 可解析，`min ≤ max` |
| `name` | 是 | `en` 1–80 字符；`zh` 可选但给出时 1–80 |
| `description` | 否 | 每种语言 ≤600 字符 |
| `capabilities` | 否 | 见能力表，不重复 |
| `permissions` | 否 | 见权限表，不重复 |
| `requires` | 否 | `id` 合法、非自身、`range` 可解析、不重复 |
| `conflicts` | 否 | `id` 合法、非自身、不重复 |
| `entry` | 是 | 相对 `.json` 路径 |
| `icon` | 否 | 相对路径且必须出现在 `resources` |
| `resources` | 否 | ≤512 项；给出时**必须包含 entry**；`sha256` 为 64 位小写十六进制 |
| `bundle` | bundle 必需 | 非空 `members[{id,version}]`，不含自身，不重复 |

### 能力（宿主 API 面）

`media.read` `library.browse` `playback.prepare` `state.read` `state.write` `series.read` `discovery.read` `history.read` `history.write` `account.read` `preferences.read` `preferences.write`

### 权限（用户同意的数据后果）

`history.record` `likes.write` `favorites.write` `progress.write` `notifications`

安装前必须展示**新增**权限与受影响的依赖；不得预勾选，也不得默认整套安装。

## 5. `experience.json`

```json
{
  "schema": "localreel.experience/v1",
  "id": "lr.official.immersive",
  "api": 1,
  "startup": { "page": "discover", "fallback": "library", "mode": "page" },
  "navigation": { "tabs": ["discover", "library", "profile"] },
  "tabs": [
    { "key": "discover", "label": { "en": "Discover", "zh": "发现" },
      "icon": "clapperboard", "page": "discover", "order": 10 }
  ],
  "pages": { "discover": { "node": { "type": "immersiveStage", "bind": "discovery.items" } } },
  "gestures": { "vertical": "work", "horizontal": "episode", "doubleTap": "like", "longPress": "rate2" },
  "endPolicy": { "default": "nextEpisode", "options": ["nextEpisode", "nextWork", "loop", "pause"] },
  "player": { "overlay": [], "inline": [] },
  "profile": [
    { "key": "history", "label": { "en": "Watch history", "zh": "观看历史" },
      "icon": "history", "action": { "type": "navigate", "page": "history" } }
  ],
  "settings": [
    { "key": "autoNext", "label": { "en": "Autoplay next" }, "kind": "toggle", "pref": "autoNext" }
  ],
  "data": {
    "discovery": { "strategy": "random", "scope": "library", "page_size": 12 },
    "sort": [{ "key": "recent", "label": { "en": "Recent" }, "field": "recent", "direction": "desc" }]
  }
}
```

### 节点类型（封闭集合）

容器：`stack` `row` `column` `scroll` `list` `grid` `safeArea` `drawer` `overlay` `section`
叶子：`text` `image` `icon` `spacer` `divider` `search` `chips` `button` `progress` `cover` `folderCard` `mediaCard` `episodeGrid` `historyList` `profileList` `settingsList` `backButton` `badge` `empty` `immersiveStage` `playerSurface` `playerControls` `episodeDrawer`

未知类型 → `node_unknown`。容器必须有 `children` 或 `bind`，否则 `document_json`。叶子不得有 `children`。

### 数据绑定（封闭集合）

`library.media` `library.folders` `works.items` `series.episodes` `discovery.items` `history.items` `account.profile` `state.flags`

包**不能**声明 URL。宿主用自己的已认证会话取数。未知绑定 → `binding_unknown`。

### 动作（封闭集合）

| `type` | 参数 | 含义 |
|---|---|---|
| `navigate` | `page` | 进入本包内某页；未知页 → `page_unknown` |
| `open` | `target`: `item`\|`media`\|`series`\|`folder`\|`history` | 打开详情 |
| `play` | `target`: `item`\|`next`\|`previous`\|`queue`\|`random` | 起播 |
| `toggle` | `name`: `liked`\|`favorite` | 复用服务端账号状态 |
| `command` | `name` ∈ 命令表 | 宿主实现的动作 |
| `back` / `close` / `settings` | — | 导航 |

命令表：`seek` `rate` `fullscreen` `episodes` `historyMode` `deleteHistory` `playQueue` `install` `ignore` `uninstall` `refresh` `switchExperience` `restorePure`

### 样式只接受令牌

`gap`/`padding`/`padding_x`/`padding_y`/`margin` ∈ `none xs sm md lg xl xxl hero`；`tone` ∈ `fg muted faint accent accentInk white liked danger success`；`size` ∈ `micro tiny caption small body reading title heading display`；`radius` ∈ `none sm md lg sheet pill`；`align` ∈ `start center end stretch space-between`；`columns` 1–6；`aspect` 0.2–4.0。

**不接受任何十六进制颜色或像素值**。这样包不可能引入未经批准的配色，也只能使用 `localreel-design` 的语义令牌。

### 其他受限集合

- 图标：`clapperboard library settings user search heart bookmark history play pause next previous volume volume-off maximize minimize menu more check x monitor sparkles episodes folder arrow-left arrow-right clock trash download refresh`
- 手势：`vertical: work|none`，`horizontal: episode|none`，`doubleTap: like|none`，`longPress: rate2|none`
- 结束策略：`nextEpisode` `nextWork` `loop` `pause`
- 启动模式：`discover` `library` `continue` `last` `page`
- 偏好键：`autoNext` `keepAwake` `compatible` `feedMuted` `watchMuted` `watchVolume`
- 排序字段：`recent` `title` `duration` `episode`；方向：`asc` `desc`

### 限额

页面 ≤64，标签 ≤8，节点 ≤2000，深度 ≤24，个人入口/设置键不重复。超限 → `tree_too_big` / `tree_too_deep` / `duplicate_key`。

## 6. 错误码

三端对同一非法输入必须给出同一 `code`（`code: 说明`）。完整清单：

| 区域 | 代码 |
|---|---|
| 包 | `package_too_large` `archive_invalid` `unsafe_entry` `too_many_entries` `extracted_too_large` `bytes_mismatch` |
| 清单 | `manifest_too_large` `manifest_json` `schema_unsupported` `id_invalid` `version_invalid` `kind_invalid` `name_invalid` `description_invalid` `platform_unsupported` `host_range_invalid` `host_incompatible` `capability_unknown` `permission_unknown` `dependency_invalid` `dependency_cycle` `conflict_self` `entry_invalid` `entry_missing` `resource_missing` `resource_unsafe` `resource_digest_mismatch` |
| 文档 | `document_json` `page_unknown` `node_unknown` `action_invalid` `binding_unknown` `tree_too_deep` `tree_too_big` `duplicate_key` |

`fixtures/` 每个用例声明期望阶段（`manifest` / `document` / `package`）与代码；三端按同一顺序校验（先清单后文档），因此同一个坏输入只会报同一个码。

## 7. 安装状态机

`available → details/ignored → confirmed → downloading → verifying → staged → activated → installed`

- 升级保留旧版本；失败继续用旧版。
- 套装任一成员失败 → 回到安装前，已单独安装的包不被误删。
- 断网、进程中止、磁盘不足、服务器撤回、摘要不匹配分别有独立结果与文案。
- 离线**不**把已装扩展当作被撤回；只有明确撤回才停请求并告知。
- 设备状态按 `server_id + user_id + device_id` 划分；安装包缓存与个人授权、进度分开。

## 8. 分发接口

均相对 `/api/v1`，见 `docs/contracts/experience-api.md`。

| 操作 | 端点 | 角色 |
|---|---|---|
| 目录 | `GET /extensions/catalog` | 任意登录账号 |
| 包体 | `GET /extensions/:id/:version/artifact` | 任意登录账号（可见性校验） |
| 文档 | `GET /extensions/:id/:version/document` | 同上 |
| 资源 | `GET /extensions/:id/:version/assets/*path` | 同上 |
| 变更 | `GET /extensions/events?since=` | 任意登录账号 |
| 预检 | `POST /admin/extensions/inspect` | 管理员 |
| 上架 | `POST /admin/extensions/publish` | 管理员 |
| 撤回 | `POST /admin/extensions/:id/:version/withdraw` | 管理员 |
| 列表 | `GET /admin/extensions` | 管理员 |

## 9. 兼容承诺

- 旧存储插件 `localreel.plugin/v1` 不变：解析在体验包分支之后，旧包不会被当成体验包。
- 旧手机连新服务器：只使用原有 `/media`、`/feed`、`/series`、`/state`，看不到也不请求扩展接口（新接口 404 时客户端按纯净模式继续）。
- 新手机连旧服务器：目录接口 404 → 扩展中心显示"这台电脑还没有登记扩展"，基础播放照常。
- 撤回、卸载都不删除观看进度、喜欢、收藏与历史；只停用该包的贡献点。
