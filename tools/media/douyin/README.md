# douyin

把一条公开抖音视频下到 `~/Downloads/avs`，优先用本机 Chrome 的登录 Cookie，没有 Cookie 就匿名跑。

输入三种形态都吃：`v.douyin.com` 短链、整段分享文案（里面夹着短链）、`douyin.com[/share]/video|note/<id>` 或纯 aweme id。

默认只下高度不超过 1080 的那一档。播放接口的 `ratio=default` 会给出原片（这条样本是 3840x2160，约 1.2GB）。`ratio=1080p` 才是 1920x1080，约 57MB。程序先用 Range 读帧尺寸，高度超限就不下完整文件。

```text
分享文案 / 短链 / 页面 URL / aweme id
        |
        +-- 无 id? --> 抽出 URL --> curl -L 跟随重定向 --> /video|/note/<id>
        |
        v
Chrome Cookies（可选）-- sessionid / ttwid，解不出就匿名
        |
        v
aweme detail --> play_addr 里的 video key
        |
        v
play?ratio=1080p   (skip ratio=default unless --max-height > 1080)
        |
        v
Range 2MB --> tkhd width/height
        |
        +-- height > cap --> try the next lower ratio
        |
        `-- height ok --> save ~/Downloads/avs/<标题>-<id>-<实际高度>p.mp4
```

## 运行

```bash
mkdir -p .tmp
rustc --edition 2021 -D warnings -O tools/media/douyin/src/main.rs -o .tmp/douyin-dl
.tmp/douyin-dl --self-test
.tmp/douyin-dl 'https://v.douyin.com/<code>/'
.tmp/douyin-dl '1.20 复制打开抖音… https://v.douyin.com/<code>/ :4pm …'
.tmp/douyin-dl 'https://www.douyin.com/video/<aweme_id>'
```

Cookie 只留在临时文件里，权限 `0600`，进程结束就删。不要把 Cookie 或视频提交进仓库。

## 旗标

| 旗标 | 默认 | 作用 |
| --- | --- | --- |
| `-o` | `~/Downloads/avs/<标题>-<id>-<实际高度>p.mp4` | 输出路径。默认落在 `~/Downloads/avs`，后缀是**实际选中那一档**的高度 |
| `--max-height` | `1080` | 允许的最大画面高度。大于 1080 才会去请求 `default` 原片 |
| `--check-cookies` | | 只检查 Chrome 里有没有抖音登录态，不打印 Cookie 值 |
| `--self-test` | | 跑内置向量，不访问网络 |

Chrome 里没有 `douyin.com` 的 `sessionid` 时不退出，打一行提示后匿名继续（`--check-cookies` 仍然只做体检）。2026-12-09 实测：匿名请求 `aweme/v1/aweme/detail` 与 `play?ratio=1080p` 都能拿到 1920x1080 的 `206 Partial Content`。

## 失败

| 现象 | 含义 |
| --- | --- |
| 没有 sessionid | 只是提示，会匿名继续；高画质档位可能被降级 |
| 详情里没有 video id | 图文（`/note/`）作品没有视频轨，本工具只处理视频 |
| 短链落地页里没有 aweme id | 短链过期或被改成直播/图文页 |
| 画面高度超限 | 这一档是原片。不要改去下 `ratio=default`，除非明确提高 `--max-height` |
| 三档都没有合格帧 | 接口没给 1080/720/540，或返回的不是 mp4 |
