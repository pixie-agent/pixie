#!/bin/bash
# 把失败输出写进 step summary（网页可见）和注解（匿名 API 可读：
# GET /repos/<owner>/<repo>/check-runs/<job id>/annotations）。匿名读不到 Actions 日志。
# 用法 1（cargo check）：report-cargo-check.sh <src-tauri 目录> <临时目录> <标签>
#   自己重跑一次 cargo check 取输出：错误在前（带上下文）、unused 告警在后。
# 用法 2（现成日志）：report-cargo-check.sh --from-log <日志文件> <临时目录> <标签> [末尾行数]
#   不跑命令，把日志去色、去 CR 后取末尾 N 行（默认 60）写进注解。前端三件套
#   等非 cargo 步骤用它上报。
# 永远以 0 退出：报告步骤自己失败会盖掉真正的失败原因（pipefail 下 grep 无匹配也会）。
set +e
MODE="$1"
if [ "$MODE" = "--from-log" ]; then
  LOG="$2"
  TMPDIR_="$3"
  LABEL="$4"
  TAILN="${5:-60}"
  TITLE="$LABEL"
  HEADER="## log tail (${LABEL})"
else
  SRC="$1"
  TMPDIR_="$2"
  LABEL="$3"
  LOG="$TMPDIR_/cargo-check.log"
  ( cd "$SRC" && cargo check --all-targets --locked --color never ) > "$LOG" 2>&1
  rc=$?
  TITLE="cargo check $LABEL rc=$rc"
  HEADER="## cargo check failure (${LABEL}), rerun rc=${rc}"
fi
PLAIN="$TMPDIR_/report.plain.log"
SUMMARY="$TMPDIR_/report.summary.log"
# 去掉终端颜色码（保险：CI 上实测命令行 --color never 之外仍有残留来源）和 CR（Windows 输出）。
sed -E $'s/\x1b\\[[0-9;]*[A-Za-z]//g' "$LOG" | tr -d '\r' > "$PLAIN"

if [ "$MODE" = "--from-log" ]; then
  tail -n "$TAILN" "$PLAIN" > "$SUMMARY"
else
  # 错误在前（每个带 12 行上下文：文件、行号、代码片段、help），未使用的告警在后、只带 4 行：
  # 摘要有长度上限，告警多了会把真正的错误挤出去。
  {
    grep -n -E "^error" -A12 "$PLAIN" | head -100
    grep -n -E "^warning: unused" -A4 "$PLAIN" | head -40
  } > "$SUMMARY"
fi

{
  echo "$HEADER"
  echo '```'
  cat "$SUMMARY"
  echo '```'
  echo "last 15 lines:"
  echo '```'
  tail -15 "$PLAIN"
  echo '```'
} >> "${GITHUB_STEP_SUMMARY:-$TMPDIR_/GITHUB_STEP_SUMMARY}"

# 注解数据里的 % CR LF : , 必须转义；单条控制在 3400 字符内，最多 8 条。
n=0
while IFS= read -r chunk; do
  n=$((n + 1))
  [ "$n" -le 8 ] || break
  echo "::error title=${TITLE} part ${n}::${chunk}"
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
  # 摘要为空（没有 error 行 / 日志为空）：把去掉进度行后的末尾原样带上
  tail_txt="$(grep -v -E '^[[:space:]]*(Compiling|Checking|Downloaded|Downloading|Updating|Fresh|Finished)' "$PLAIN" | tail -15 | cut -c1-300 | tr '\n' ' ' | cut -c1-1600 \
    | sed -e 's/%/%25/g' -e 's/::/%3A%3A/g' -e 's/,/%2C/g')"
  [ -n "$tail_txt" ] || tail_txt="produced no output"
  echo "::error title=${TITLE} (no matching lines)::${tail_txt}"
fi
exit 0
