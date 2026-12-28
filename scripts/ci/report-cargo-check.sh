#!/bin/bash
# 把一次 cargo check 的失败写进 step summary（网页可见）和注解（匿名 API 可读：
# GET /repos/<owner>/<repo>/check-runs/<job id>/annotations）。匿名读不到 Actions 日志。
# 用法：report-cargo-check.sh <src-tauri 目录> <RUNNER_TEMP 或可写临时目录> <标签>
# 永远以 0 退出：报告步骤自己失败会盖掉真正的失败原因（pipefail 下 grep 无匹配也会）。
set +e
SRC="$1"
TMPDIR_="$2"
LABEL="$3"
LOG="$TMPDIR_/cargo-check.log"
PLAIN="$TMPDIR_/cargo-check.plain.log"
SUMMARY="$TMPDIR_/cargo-check.summary.log"
( cd "$SRC" && cargo check --all-targets --locked --color never ) > "$LOG" 2>&1
rc=$?
# 去掉终端颜色码（保险：CI 上实测命令行 --color never 之外仍有残留来源）
sed -E $'s/\x1b\\[[0-9;]*[A-Za-z]//g' "$LOG" | tr -d '\r' > "$PLAIN"
# 错误在前（每个带 12 行上下文：文件、行号、代码片段、help），未使用的告警在后、只带 4 行：
# 摘要有长度上限，告警多了会把真正的错误挤出去。
{
  grep -n -E "^error" -A12 "$PLAIN" | head -100
  grep -n -E "^warning: unused" -A4 "$PLAIN" | head -40
} > "$SUMMARY"

{
  echo "## cargo check failure (${LABEL}), rerun rc=${rc}"
  echo '```'
  cat "$SUMMARY"
  echo '```'
  echo "last 15 lines:"
  echo '```'
  tail -15 "$PLAIN"
  echo '```'
} >> "$TMPDIR_/GITHUB_STEP_SUMMARY"

# 注解数据里的 % CR LF : , 必须转义；单条控制在 3400 字符内，最多 8 条。
n=0
while IFS= read -r chunk; do
  n=$((n + 1))
  [ "$n" -le 8 ] || break
  echo "::error title=cargo check ${LABEL} rc=${rc} part ${n}::${chunk}"
done < <(
  cut -c1-300 "$SUMMARY" | awk '
      {
        line = $0
        gsub(/%/, "%25", line)
        gsub(/::/, "%3A%3A", line)
        gsub(/,/, "%2C", line)
        if (length(buf) + length(line) + 3 > 3400) { print buf; buf = "" }
        buf = (buf == "" ? line : buf "%0A" line)
      }
      END { if (buf != "") print buf }'
)
if [ "$n" -eq 0 ]; then
  # 没有 error 开头的行：把去掉进度行后的末尾原样带上（下载失败、构建脚本崩、第二次通过等）
  tail_txt="$(grep -v -E '^[[:space:]]*(Compiling|Checking|Downloaded|Downloading|Updating|Fresh|Finished)' "$PLAIN" | tail -15 | cut -c1-300 | tr '\n' ' ' | cut -c1-1600 \
    | sed -e 's/%/%25/g' -e 's/::/%3A%3A/g' -e 's/,/%2C/g')"
  [ -n "$tail_txt" ] || tail_txt="rerun produced no output beyond progress lines"
  echo "::error title=cargo check ${LABEL} rc=${rc} (no error lines)::${tail_txt}"
fi
exit 0
