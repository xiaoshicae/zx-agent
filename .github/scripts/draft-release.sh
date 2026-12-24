#!/usr/bin/env bash
# 把已经校验过的包放进 release 草稿。已发布的 release 在这里不再改动。
set -euo pipefail

: "${GH_REPO:?GH_REPO is required}"
: "${RELEASE_TAG:?RELEASE_TAG is required}"
: "${RUNNER_TEMP:?RUNNER_TEMP is required}"

# 用列表查询，才能把“没有这个 release”与认证、网络失败区分开；
# 翻页是为了重跑旧 tag 的发布时也找得到它。
gh api --paginate --slurp "repos/$GH_REPO/releases?per_page=100" > "$RUNNER_TEMP/releases.json"
release_state="$(jq -r --arg tag "$RELEASE_TAG" '
  [.[][] | select(.tag_name == $tag)] |
  if length == 0 then "missing"
  elif length == 1 and .[0].draft then "draft"
  else "published"
  end
' "$RUNNER_TEMP/releases.json")"

case "$release_state" in
  missing)
    gh release create "$RELEASE_TAG" --repo "$GH_REPO" --draft --verify-tag \
      --title "$RELEASE_TAG" --generate-notes
    ;;
  draft)
    ;;
  *)
    echo "Release $RELEASE_TAG is already published; refusing to replace its assets." >&2
    exit 1
    ;;
esac

# 只有草稿的附件可以替换，所以失败的运行可以在发布之前重试。
gh release upload "$RELEASE_TAG" dist/* --repo "$GH_REPO" --clobber
release_url="$(gh release view "$RELEASE_TAG" --repo "$GH_REPO" --json url --jq .url)"
printf 'Release draft: %s\n' "$release_url"
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  printf 'Release draft: %s\n' "$release_url" >> "$GITHUB_STEP_SUMMARY"
fi
