# 依赖体检 · Flint 插件

一次看全 `brew`、`npm -g`、`pip` 里可升级的包。

- **搜索**：`依赖` / `deps` / `outdated` 打开窗口；装过一次之后，副标题会带上上次的结果数量。
- **检查**：窗口里点「检查」（或「重新检查」）依次运行三个包管理器的只读查询，结果显示为列表；顶部筛选按管理器分组，输入框按包名/版本过滤。第一次打开窗口会有一行「检查可升级的包」，点整行即可开始；检查走网络，通常几秒到十几秒，期间窗口没有进度条。
- **复制**：点行复制该包的升级命令（`brew upgrade xz` / `npm install -g foo@latest` / `pip3 install -U foo`），「复制全部命令」把整页拼成多行脚本。
- **不替你升级**：插件只复制命令。升级是不可逆的，不该因为权限提示被允许过一次就悄悄执行。
- **删除（二次确认）**：行的次要动作「删除」只把要执行的命令写到状态栏，不运行任何东西；再点一次行上的「确认卸载」（或状态栏的「确认卸载 x」）才会执行。删除后该行消失，缓存作废，下次打开窗口提示重新检查。

## 权限

| 能力 | 用途 |
| --- | --- |
| `ui.window` | 自己的窗口 |
| `shell.exec` | 检查用 `brew outdated` / `npm outdated -g` / `pip3 list --outdated`；删除用 `brew uninstall` / `npm uninstall -g` / `pip3 uninstall -y`。首次会询问，选「始终允许」只问一次 |
| `clipboard.write` | 复制升级命令 |
| `storage.kv` | 保存上次检查结果（`deps-last`），重启后不用重新扫描 |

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

程序按候选路径依次尝试：宿主在弹提示前就会拒绝不存在的程序，所以试错没有权限成本。`npm outdated` 和 `pip list --outdated` 在**找到**可升级包时退出码是 1，插件按输出而不是退出码判断成功。三个 JSON 解析器各有固定输出样例的单元测试；删除命令（含 cask 区分与 `-y`）也有单元测试。

## 构建

```bash
cargo test
cargo build --release
cp target/release/flint-plugin-deps .
flint plugin pack .            # → dev.flint.deps-0.2.0.flintplugin
flint plugin install dev.flint.deps-0.2.0.flintplugin
```

## 发布

`git tag v<version> && git push origin v<version>` 触发 release workflow：macOS universal（arm64 + x86_64）与 Windows x86_64 各打一个 `.flintplugin`，并上传到 GitHub Release。也可以用 `workflow_dispatch` 对已有 tag 重新构建（`publish=false` 时只留 artifact，不动 release）。
