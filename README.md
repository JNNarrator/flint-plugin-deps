# 依赖体检 · Flint 插件

一次看全 `brew`、`npm -g`、`pip` 里可升级的包。

- **搜索**：`依赖` / `deps` / `outdated` 打开窗口；装过一次之后，副标题会带上上次的结果数量。
- **检查**：窗口里点「检查」（或「重新检查」）依次运行三个包管理器的只读查询，结果显示为列表；顶部筛选按管理器分组，输入框按包名/版本过滤。第一次打开窗口会有一行「检查可升级的包」，点整行即可开始；检查走网络，通常几秒到十几秒，期间窗口没有进度条。
- **复制**：点行复制该包的升级命令（`brew upgrade xz` / `npm install -g foo@latest` / `pip3 install -U foo`），「复制全部命令」把整页拼成多行脚本。
- **不替你升级**：插件只复制命令。升级是不可逆的，不该因为权限提示被允许过一次就悄悄执行。
- **删除（二次确认）**：行的次要动作「删除」只把要执行的命令写到状态栏，不运行任何东西；再点一次行上的「确认卸载」（或状态栏的「确认卸载 x」）才会执行。删除后该行消失，缓存作废，下次打开窗口提示重新检查。
- **缓存（同一个窗口的第二个模式）**：模式切换单独占一行（分段控件），不和「全部 / brew / npm / pip」这些筛选 chip 挤在一起——切模式会整页换内容，筛选 chip 也会跟着出现或消失，同一行会让工具栏一会儿长一会儿短。缓存模式每个包管理器一行，显示缓存目录占用的空间；「清理」同样是二次确认，只删缓存（brew 用 `cleanup --prune=all`，已装包不动），清理完立刻重新测量并显示 `清理前 → 清理后`。

## 权限

| 能力 | 用途 |
| --- | --- |
| `ui.window` | 自己的窗口 |
| `shell.exec` | 检查用 `brew outdated` / `npm outdated -g` / `pip3 list --outdated`；删除用 `brew uninstall` / `npm uninstall -g` / `pip3 uninstall -y`。首次会询问，选「始终允许」只问一次 |
| `clipboard.write` | 复制升级命令 |
| `storage.kv` | 保存上次检查与缓存测量结果（`deps-last` / `cache-last`），重启后不用重新扫描 |

## 缓存做什么

| 管理器 | 目录从哪来（只读） | 大小怎么量 | 清理命令 |
| --- | --- | --- | --- |
| brew | `brew --cache` | `du -sk` | `brew cleanup --prune=all` |
| npm | `npm config get cache`（再量 `_cacache`） | `du -sk` | `npm cache clean --force` |
| pip | `pip3 cache dir` | `du -sk` | `pip3 cache purge` |

- **两步**：先并行问三个目录，再并行量三份大小（`du` 走磁盘，三份一起量只付一次时间）。
- **Windows 没有 `du`**：改用一次 PowerShell 的 `Get-ChildItem -Recurse | Measure-Object`；量不到就显示「大小未知」，清理命令照常可用。
- **确认文案带目录**：「再点一次「确认清理」运行：`brew cleanup --prune=all`（`~/Library/Caches/Homebrew`，清掉已下载的安装包缓存与旧版本，已安装的包不动；下次安装或升级会重新下载）」。清理只删缓存，不卸载任何包。
- **为什么 brew 带 `--prune=all`**：普通 `brew cleanup` 会保留每个已安装 formula 当前版本的下载缓存（为了重装不再下载），所以满缓存时几乎什么都不删——实测 820 MB 一点没少。`--prune=all` 才会真正清掉这些 bottle；已装的包和 cask 不受影响，只是下次安装/升级要重新下载。`-s`（scrub）不够：它只多删已卸载包的缓存。
- **npm 量的是 `_cacache`**：`npm config get cache` 给出整个 `~/.npm`，但 `npm cache clean --force` 只删其中的 `_cacache`（`_logs`、`_npx` 保留）。量整个 `~/.npm` 会出现「清了但数字没怎么降」，所以测量（和确认文案里的目录）都指向 `_cacache`。
- **清理后立刻重新测量**：清理成功后单独再跑一次 `du -sk`（只量被清的那个目录），行直接显示 `820 MB → 12 MB（已清理）`，工具栏汇总同步更新；下次「重新检查」后箭头消失。只有第二次测量拿不到结果时行才标成「刚刚清理（清理前 820 MB）· 点「重新检查」重新测量」。
- **两个模式互不覆盖**：可升级结果存 `deps-last`，缓存结果存 `cache-last`。
- **模式行为独立一行**：chip 带 `"group":"mode"`，宿主把这一类画成单独的分段控件；旧宿主不认识该字段时会照旧画在同一行（0.3.0 的样子），功能不受影响。

## 删除做什么

| 管理器 | 执行的命令 |
| --- | --- |
| brew formula | `brew uninstall <name>` |
| brew cask | `brew uninstall --cask <name>` |
| npm 全局包 | `npm uninstall -g <name>` |
| pip | `pip3 uninstall -y <name>` |

- **确认在哪**：宿主的「始终允许」是给只读检查的；删除的确认由插件自己负责——第一次点击只显示命令，第二次点击才执行。确认里显示的是**实际会运行的路径**（如 `/opt/homebrew/bin/brew uninstall xz`），不是终端里的 `brew`。
- **为什么带 `-y`**：宿主运行命令时 stdin 是关闭的，交互式卸载会卡到 30 秒超时；`pip3 uninstall -y` 是唯一需要显式跳过确认的参数。
- **失败不改行**：退出码非 0 时该行保留，状态栏给出 stderr 第一行（如 Homebrew 拒绝卸载有依赖的包）。超时不代表没卸载，提示用「重新检查」确认。
- **不自动重新检查**：卸载本身最多占满 30 秒预算，再跑一次网络扫描会超出窗口事件预算，所以剩下的行是上次检查的结果。

## 为什么打开窗口不自动检查

打开窗口的调用只有 3 秒预算，而首次 `shell.exec` 要等权限提示，`npm` / `pip` 还要访问网络。所以打开时显示上次结果或一句提示，检查由「检查」按钮触发（宿主给窗口事件 40 秒预算）。

## 实现

| 平台 | brew | npm | pip |
| --- | --- | --- | --- |
| macOS | `/opt/homebrew/bin/brew` → `/usr/local/bin/brew` → `brew` | 同左（`npm`） | `pip3`（Homebrew → `/usr/local` → `/usr/bin` → PATH） |
| Windows | 未安装时显示「brew 未安装」 | `npm` | `pip3` |

程序按候选路径依次尝试：宿主在弹提示前就会拒绝不存在的程序，所以试错没有权限成本。`npm outdated` 和 `pip list --outdated` 在**找到**可升级包时退出码是 1，插件按输出而不是退出码判断成功。三个 JSON 解析器各有固定输出样例的单元测试；删除命令（含 cask 区分与 `-y`）、缓存命令、`du` 与 PowerShell 两种大小输出、模式切换也有单元测试。

## 构建

```bash
cargo test
cargo build --release
cp target/release/flint-plugin-deps .
flint plugin pack .            # → dev.flint.deps-0.3.2.flintplugin
flint plugin install dev.flint.deps-0.3.2.flintplugin
```

## 发布

`git tag v<version> && git push origin v<version>` 触发 release workflow：macOS universal（arm64 + x86_64）与 Windows x86_64 各打一个 `.flintplugin`，并上传到 GitHub Release。也可以用 `workflow_dispatch` 对已有 tag 重新构建（`publish=false` 时只留 artifact，不动 release）。
