# ph

把一条公开 PH（成人站）视频下成 progressive MP4 到 `~/Downloads/avs`。单文件
Rust applet（纯 std + 外部 `curl`），与 `tools/media/douyin` 同一模式。目录名
与二进制名都刻意用缩写 `ph`，避免命令行历史/目录树里出现站名原文。

```text
URL / viewkey / 纯 token
        |
        v
view_video.php  (age cookies + platform=pc, curl cookie jar 记录会话)
        |
        v
flashvars: 标题 / 时长 / get_media token URL
        |
        v
/video/get_media  (必须带页面会话 cookie，否则返回 [] ；签名绑定出口 IP)
        |
        v
progressive MP4 清晰度档位 (240..1080, ev.phncdn.com, mp4+aac 单文件)
        |
        v
Range 2MB 探针: 读 tkhd 实测高度, 超过 --max-height 就换下一档
        |
        v
断点续传下载 (.part) -> ~/Downloads/avs/<标题>-<viewkey>-<实际高度>p.mp4
```

## 机制备忘（2026-12-10 实测）

| 通道 | 结论 |
| --- | --- |
| `flashvars.mediaDefinitions` 里的 HLS `master.m3u8` | 签名 `h=` 校验失败时 410；带全量会话 cookie 仍 410，不可用 |
| `/video/get_media`（flashvars 里 `format:"mp4"` 的 remote 项） | 匿名请求返回 `[]`；必须先 GET 页面拿会话 cookie（`sessid/ss/ua` 等），再带上 age cookies + `platform=pc` 请求，才返回全部清晰度档位的签名直链 |
| `ev.phncdn.com` 签名直链 | 绑定出口 IP（`ip=` 参数）与时间窗（`validto`），对 cookie 不敏感；`Range` 正常（206），可直接续传 |
| 页面被反爬（RNKEY JS 挑战）时 | flashvars 缺失，本工具直接报错退出；重试通常可过 |

## 用法

```bash
mkdir -p .tmp
rustc --edition 2021 -D warnings -O tools/media/ph/src/main.rs -o .tmp/ph-dl
.tmp/ph-dl --self-test
.tmp/ph-dl 'https://www.pornhub.com/view_video.php?viewkey=662a3aa6cc7cb'
.tmp/ph-dl '662a3aa6cc7cb' --proxy http://127.0.0.1:2081 --max-height 1080
```

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `<输入>` | | `view_video.php?viewkey=…` URL、整段含 URL 的文本、或裸 viewkey token |
| `-o <路径>` | `~/Downloads/avs` | 输出目录 |
| `--max-height` | `1080` | 档位上限；`defaultQuality` 的 720p 之上还有 1080p |
| `--proxy` | `$PH_PROXY` | HTTP 代理（本机 xray 是 `http://127.0.0.1:2081`） |

签名直链约 20 分钟过期（`validfrom/validto`），且绑定取页时的出口 IP——换代理出口
后旧链接失效，需整条流程重来。
