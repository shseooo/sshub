#!/bin/sh
# 어댑터를 실어 opencode를 띄운다. 기본 서버는 계정 전체가 함께 써서 어느 pane의
# 세션인지 알 수 없으므로 전용 서버(--standalone)를 쓴다.
if [ -n "${OPENCODE_CONFIG_CONTENT:-}" ]; then
  echo "sshub: OPENCODE_CONFIG_CONTENT를 이미 쓰고 있어 에이전트 연계를 실을 수 없습니다. 이 변수를 지우거나 opencode를 직접 실행하세요." >&2
  exit 1
fi
export OPENCODE_CONFIG_CONTENT={CONFIG}
exec opencode --standalone "$@"
