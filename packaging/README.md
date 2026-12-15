# Waydeck 打包与发布说明

`waydeck-dev` 组织的打包配置分工如下：

- `waydeck/packaging/systemd/waydeck.service` — `systemd --user` 服务单元
- `waydeck/packaging/nfpm.yaml` & `scripts/postinstall.sh` — 通过 nFPM 一份配置生成 `.deb` 与 `.rpm`
- `waydeck/.github/workflows/release.yml` — 打 `v*` tag 自动发布多发行版 Release 并更新 `gh-pages` 静态 Pacman 源
- **`waydeck-dev/waydeck-aur`** — Arch Linux `PKGBUILD` 与 `waydeck.install` 的单一真源（`release.yml` 会自动拉取它来构建 `.pkg.tar.zst`）

## 发布新版本

```bash
# 1. 在 waydeck-dev/waydeck 更新 Cargo.toml 中的 workspace version
# 2. 推送 waydeck-aur（如有 PKGBUILD 变更）
# 3. 在 waydeck 打 tag 并推送
git tag v0.1.0
git push origin main --tags
```

GitHub Actions 会自动产出并上传到 Release：
- `waydeck-<ver>-x86_64-linux.tar.gz`
- `waydeck_<ver>_amd64.deb`
- `waydeck-<ver>-1.x86_64.rpm`
- `waydeck-<ver>-1-x86_64.pkg.tar.zst`（以及可选 `.sig`）
- `SHA256SUMS`

并同步更新 `gh-pages` 分支下的 `x86_64/waydeck.db` 静态 Pacman 源。

## 一次性启用 GitHub Pages

在 `waydeck-dev/waydeck` 仓库 **Settings → Pages → Build and deployment**：
- **Source**: `Deploy from a branch`
- **Branch**: `gh-pages` / `/ (root)`

启用后，Arch 系用户在 `/etc/pacman.conf` 添加：

```ini
[waydeck]
SigLevel = Optional TrustAll
Server = https://waydeck-dev.github.io/waydeck/$arch
```

然后安装与更新：

```bash
sudo pacman -Sy waydeck
sudo pacman -Syu
```

> 可选 GPG 签名：在 GitHub Secrets 中配置 `PACMAN_GPG_PRIVATE_KEY`（和可选的 `PACMAN_GPG_PASSPHRASE`），流水线会自动给 `.pkg.tar.zst` 和 `waydeck.db.tar.gz` 签名。
