# local-infra (`linf`)

`linf`는 하나의 Docker Target 안에서 PostgreSQL 데이터베이스와 MinIO 버킷을 프로젝트별로 분리해 관리하는 터미널 앱입니다. 로컬 Docker와 SSH 원격 Docker를 같은 명령 모델로 다루며, 접속 문자열·`.env`·백업·SSH 터널을 함께 관리합니다.

- PostgreSQL과 MinIO는 Target별 공유 엔진 컨테이너 하나씩만 사용
- DB/버킷마다 전용 사용자 또는 액세스 키 생성
- 접속 URL과 `.env` 블록을 stdout 또는 클립보드로 제공
- SSH Target, 호스트 키 지문 확인, 로컬 터널, 스트리밍 백업/복원
- 기본 TUI와 자동화용 JSON 출력
- PostgreSQL 전용 SQL 작업공간: 편집·실행·catalog·result 탐색·CSV/JSON export

## 요구 사항

| 환경 | 필요 항목 |
| --- | --- |
| macOS 13+ | Docker Desktop, OpenSSH, 80×24 이상 터미널 |
| Linux x86_64 / aarch64 (glibc 2.35+: Ubuntu 22.04+, Debian 12+, Fedora, Arch/Omarchy) | Docker Engine 또는 Docker Desktop, OpenSSH, `docker` 그룹 권한, 80×24 이상 터미널. 클립보드 복사는 OSC 52 터미널 또는 `wl-copy`/`xclip` |
| 원격 Target | SSH 접근 권한과 대상 호스트의 Docker CLI 권한 |

`psql`, `pg_dump`, `pg_restore`, `mc`를 호스트에 설치할 필요는 없습니다. 엔진 컨테이너 안의 도구를 사용합니다.

Docker daemon은 실행 중이어야 합니다. `linf doctor`가 Docker CLI와 daemon 상태를 먼저 검사합니다. 원격 Docker 사용자는 대상 서버에서 Docker를 실행할 권한이 있어야 합니다.

비밀번호와 액세스 키는 어느 플랫폼에서든 OS 키체인이나 Secret Service가 아니라 상태 디렉터리의
`0600` 로컬 암호화 금고에 저장됩니다. 데스크톱 세션, 헤드리스 서버, 코딩 에이전트 어디서 실행해도
같은 값을 복구할 수 있습니다. 바이너리는 D-Bus 같은 시스템 라이브러리에 링크하지 않습니다.
금고 키(`machine.key`)도 같은 디렉터리에 있으므로, 이 방식은 다른 사용자와 실수로 공개되는 파일로부터
보호할 뿐 상태 디렉터리를 읽을 수 있는 사람에게는 장벽이 아닙니다. 그 경우 `secrets.mode = "file"`로
passphrase를 요구하세요.

### Arch Linux / Omarchy

Omarchy(Arch + Hyprland)에서는 Docker Engine을 systemd로 켜고 로그인 사용자를 `docker` 그룹에
넣으면 됩니다. Wayland 클립보드 헬퍼 `wl-clipboard`는 Omarchy에 기본 포함되어 있고, Alacritty와
Ghostty는 OSC 52를 지원하므로 원격 SSH 세션에서도 복사가 동작합니다.

```sh
sudo pacman -S --needed docker openssh wl-clipboard
sudo systemctl enable --now docker
sudo usermod -aG docker "$USER"   # 적용하려면 다시 로그인하거나 `newgrp docker`
linf doctor
```

`linf doctor`는 소켓 권한 문제("현재 사용자가 Docker 소켓을 열 권한이 없습니다")와 데몬이 꺼진
경우를 구분해 알려 줍니다.

## 설치

### One-command install — 권장

```sh
curl -fsSL https://apps.nomadable.io/local-infra/install | bash
```

installer는 운영체제와 CPU를 감지하고, archive와 SHA-256을 검증한 뒤
`${LINF_INSTALL_DIR:-$HOME/.local/bin}/linf`에 설치합니다. root로 실행하지 않으며,
macOS Apple Silicon/Intel과 Linux x86_64/aarch64 (glibc 2.35+)를 지원합니다.

특정 버전을 설치하거나 기본 설치 경로를 바꾸려면 installer 인자를 전달하세요.

```sh
curl -fsSL https://apps.nomadable.io/local-infra/install | bash -s -- \
  --version vX.Y.Z --install-dir "$HOME/.local/bin"
```

### 최신 버전으로 업데이트

`linf update`는 현재 버전과 GitHub의 최신 안정 릴리즈를 먼저 비교합니다. 최신이면
다운로드·설치 없이 현재/최신 버전만 알려주고, 새 릴리즈가 있을 때만 현재 설치 경로를
업데이트합니다.

```sh
linf update
linf --version
```

소스 빌드(`target/debug` 또는 `target/release`)는 실수로 덮어쓰지 않도록 거부합니다.
그 경우에는 `cargo install --path . --locked`로 다시 설치하세요.

### GitHub Release archive — 수동 설치

[Releases](https://github.com/nomadable/local-infra/releases)에서 운영체제와 CPU에 맞는 archive를 받습니다.

| 시스템 | asset 이름 |
| --- | --- |
| macOS Apple Silicon | `linf-aarch64-apple-darwin.tar.gz` |
| macOS Intel | `linf-x86_64-apple-darwin.tar.gz` |
| Linux x86_64 (glibc 2.35+) | `linf-x86_64-unknown-linux-gnu.tar.gz` |
| Linux aarch64 (glibc 2.35+) | `linf-aarch64-unknown-linux-gnu.tar.gz` |

```sh
# 예: macOS Apple Silicon
TARGET=aarch64-apple-darwin
ASSET="linf-${TARGET}"

tar -xzf "${ASSET}.tar.gz"
mkdir -p "$HOME/.local/bin"
install -m 0755 ./linf-*-"${TARGET}"/linf "$HOME/.local/bin/linf"

# ~/.local/bin 이 PATH에 없다면 셸 설정에 한 번 추가
export PATH="$HOME/.local/bin:$PATH"
linf --version
```

각 archive 옆의 `.sha256` 파일로 다운로드 무결성을 확인할 수 있습니다.

### 소스에서 설치

Rust 1.88 이상이 있다면 저장소에서 재현 가능한 lockfile 설치를 할 수 있습니다.

```sh
cargo install --path . --locked
linf --version
```

crates.io 배포가 시작된 뒤에는 다음 설치 경로도 지원합니다.

```sh
cargo install local-infra --locked
```

### Agent Skill로 로컬 인프라 구성

`linf`를 설치한 뒤 Agent Skill을 등록하면 Claude Code, Codex, Cursor, Gemini CLI, Copilot 같은
코딩 에이전트에게 로컬 개발용 PostgreSQL DB와 MinIO 버킷 구성을 맡길 수 있습니다. 에이전트는
프로젝트에 DB나 버킷, `DATABASE_URL`, S3 자격 증명, `.env` 값이 필요할 때 이 skill을 자동으로
불러옵니다.

```sh
# 현재 프로젝트, 이식 가능한 경로: ./.agents/skills/local-infrastructure/
linf skill install

# 특정 에이전트의 기본 경로: 예) Claude Code → ./.claude/skills/local-infrastructure/
linf skill install --agent claude        # claude | codex | cursor | gemini | copilot

# 사용자 전역: ~/.agents/skills 또는 --agent의 전역 경로(예: ~/.claude/skills)
linf skill install -g
linf skill install --agent claude -g

# 그 밖의 경로
linf skill install --dir .my-agent/skills
```

설치되는 파일은 세 개입니다. `SKILL.md`는 항상 로드되는 안전 규칙과 판단 표이고, `references/`는
에이전트가 필요할 때만 여는 상세 자료입니다.

| 파일 | 내용 |
| --- | --- |
| `SKILL.md` | 안전 규칙, 요청 유형별 처리 표, 엔진 → DB/버킷 생성 흐름, 환경별 주의 사항 |
| `references/commands.md` | 모든 `linf` 서브커맨드와 옵션, `--json` 출력 필드, `.env` 변수 이름 |
| `references/workflows.md` | 새 프로젝트 DB/버킷, `.env` 연결, 초기화, 백업·복원, 키 교체, 원격 Target, `linf doctor` 진단표 |

등록 뒤에는 새 agent 세션에서 다음처럼 요청합니다.

```text
acme용 로컬 PostgreSQL과 MinIO를 구성하고 .env에 연결값을 넣어줘.
```

Skill은 바로 Docker 명령을 조합하지 않습니다. 먼저 `linf doctor`, Target·엔진 목록을
읽고, 사용할 로컬 Target을 선택합니다. Target이 없으면 등록 명령을 먼저 보여 주고
확인을 받습니다. 이후 엔진과 DB·버킷의 `--plan` 결과 및 실제 생성 명령을 보여 준 뒤,
명시적 확인 후에만 엔진 → 프로젝트 리소스 순서로 생성하고 실제 접속을 검증합니다.

기본적으로 로컬 Docker만 대상으로 하며, 원격 Target을 추론하지 않습니다. 비밀값은
명령 인자로 전달하지 않고, 요청하지 않은 `.env` 값도 채팅·저장소·로그에 출력하지
않습니다. raw Docker/Compose, `psql`, `mc` 대신 항상 `linf` CLI를 사용합니다. 모든 명령은
`--json`을 지원하므로 에이전트는 표 대신 JSON과 종료 코드를 읽습니다.

기존 Skill은 덮어쓰지 않습니다. 새 `linf` 버전의 지침으로 명시적으로 교체할 때만
`--force`를 사용하세요. `--force`는 `references/` 파일도 함께 갱신합니다.

```sh
linf skill install --force
```

## 5분 시작

```sh
# 1. 실행 환경 확인
linf doctor

# 2. 현재 컴퓨터의 Docker를 Target으로 등록
linf target add-local --name local
linf target test local
# 3. PostgreSQL 공유 엔진 준비 — 이미 있으면 재사용
linf engine ensure local postgres 17

# 4. 프로젝트 DB와 전용 계정 생성
linf db create --target local --project acme

# 5. 앱이나 셸에서 쓸 연결 정보 출력
linf db env acme_dev
```

MinIO 버킷도 같은 Target에 만듭니다.

```sh
linf engine ensure local minio latest
linf bucket create --target local --project acme
linf bucket env acme-dev
```

명령 없이 실행하면 TUI가 열립니다.

```sh
linf
```

## 원격 Docker Target

원격 호스트의 지문은 서버 운영자가 확인한 값과 대조한 뒤 등록합니다. 비대화형 사용에서는 `--fingerprint`가 필수입니다.

```sh
# 지문을 먼저 조회하고, 신뢰할 수 있는 경로로 값을 대조
linf target verify vps.example.com

# 대조한 SHA256 지문을 명시해 등록
linf target add-ssh \
  --name prod-vps \
  --host vps.example.com \
  --user deploy \
  --fingerprint 'SHA256:…'

# SSH와 원격 Docker 권한을 각각 검사
linf target test prod-vps
```

`linf`는 SSH 암호를 저장하지 않습니다. 기본적으로 `ssh-agent` 또는 `~/.ssh/config`와 개인키 경로를 사용합니다.

## PostgreSQL SQL 작업공간

`Resources`에서 DB를 선택하고 `o`를 누르거나, DB 이름을 지정해 바로 엽니다.
호스트에 `psql`을 설치할 필요 없이 Rust PostgreSQL driver가 직접 연결합니다.

```sh
# 대화형 작업공간
linf sql open acme_dev

# headless 실행, catalog, history
linf sql exec acme_dev --command 'select current_database()' --output json
linf sql catalog acme_dev
linf sql history --limit 20
```

작업공간은 여러 buffer와 crash recovery, 선택/current statement 실행(`F9`, `Ctrl+Enter`),
전체 buffer 실행(`F5`), server cancellation(`Ctrl+C`), SQL format(`F4`), catalog(`F6`),
외부 connection 관리(`F7`), history(`F8`), pane 전체 화면(`F10`)을 지원합니다.
SQL keyword와 catalog의 schema, relation, column은 두 글자부터 자동으로 제안되며 `Tab` 또는
`Enter`로 삽입합니다. `Ctrl+Space`는 빈 prefix에서도 후보를 명시적으로 엽니다. 마우스로 pane
focus, editor cursor와 drag selection, catalog와 result 선택, wheel 탐색, completion 선택을
제어할 수 있습니다. 결과는 `Ctrl+E`로 preview limit과 독립적인 CSV, JSON, JSONL 파일을
`0600` 권한으로 export합니다. export query는 writable 작업공간에서도 server-side
read-only transaction으로 다시 실행되어 쓰기 side effect를 만들지 않습니다.

외부 PostgreSQL은 별도 profile로 관리합니다. 기본값은 hostname을 검증하는 TLS
`verify-full`, `READ ONLY`, query text history 비활성, password 미저장입니다.
password는 argv나 URL로 받지 않고 prompt, stdin, `LINF_SQL_PASSWORD`만 사용합니다.

```sh
# password를 이번 connection test에만 사용하고 저장하지 않음
printf '%s\n' \"$PGPASSWORD\" | linf sql connection add staging \
  --host db.example.com --database app --user app_reader --secret-stdin

# profile 목록/검사/수정/삭제
linf sql connection list
linf sql connection test staging
linf sql connection edit staging --query-timeout 60
linf sql connection forget staging
```

선택한 **managed local PostgreSQL DB**에 관리자 SQL 작업이 필요하면 CLI 전용 명령으로 별도 profile을
등록할 수 있습니다. 기존 엔진 vault 자격 증명을 내부에서만 사용하며 원격/비관리 엔진과 non-loopback bind는 거부합니다.
실제 DB 이름·관리자 username·superuser identity를 검사한 뒤에만 profile 전용 vault 사본을 저장합니다.
비밀번호 입력/출력·DB/role 생성·비밀번호 변경은 하지 않습니다. profile 삭제는 엔진 credential을 지우지 않습니다.

```sh
# 기본 read-only. 관리 쓰기가 필요한 경우에만 --access read-write를 명시
linf sql connection add-managed-admin acme-admin --database acme_dev
linf sql connection add-managed-admin acme-bootstrap --database acme_dev --access read-write
# read-write profile도 매 session에 명시적 승인이 필요
linf sql exec acme-bootstrap --writable --confirm-profile acme-bootstrap --file -
```

이 profile은 PostgreSQL 관리자이므로 client read-only 모드는 DB 권한 격리 대체물이 아닙니다.
승인된 로컬 bootstrap에만 사용하고 앱 runtime에는 프로젝트별 제한 role을 사용하세요.
vault credential이 실제 엔진과 다르면 등록은 실패하며 profile/서버/password는 변경하지 않습니다.

외부 writable session은 profile 자체가 `read-write`를 허용하고, 매번 정확한 profile 이름을
다시 입력해야만 열립니다:

```sh
linf sql open staging --writable --confirm-profile staging
linf sql exec staging --command 'update …' \
  --writable --confirm-profile staging
```

## 자주 쓰는 명령

```sh
# 현재 상태
linf target list
linf engine list
linf db list
linf bucket list

# 앱에 넣을 값
linf db url acme_dev
linf db env acme_dev
linf bucket endpoint acme-dev
linf bucket env acme-dev

# 검증과 운영
linf db test acme_dev
linf bucket test acme-dev
linf engine logs local postgres 17

# 계획만 미리 확인
linf db create --target local --project demo --plan
linf engine ensure local postgres 17 --plan
```

파괴적 작업은 기본적으로 명시적인 확인이 필요합니다. 자동화에서만 내용을 확인한 뒤 `--yes`를 사용하세요.

```sh
linf db drop acme_dev --yes
linf engine rm local postgres 17 --volume --yes
```

`reset`은 등록 정보와 앱이 만든 Docker 리소스를 제거합니다. 실제 사용 중인 데이터가 없는지 반드시 확인하세요.

PostgreSQL 덤프에는 SQL 명령이 포함됩니다. 복원은 관리자 권한으로 실행하므로 **신뢰하는 출처의 백업만** 사용하세요. 임시 DB를 이용한 복원도 악의적으로 작성된 덤프의 다른 DB 변경을 막지 못합니다.

DB 덮어쓰기 복원은 새 DB에 먼저 복원한 후 교체합니다. 이전 DB는 별도 이름으로 보존되므로 추가 저장 공간이 필요합니다. 복원 결과에 표시되는 이름과 복구 SQL을 안전한 곳에 보관하세요. 이전 DB가 프로젝트 계정을 소유하고 있으면 프로젝트 DB 삭제 전에 해당 의존성을 정리해야 합니다.

예전 버전에서 만든 plain SQL 백업은 원본 DB 계정 이름에 의존할 수 있습니다. 해당 계정이 없다면 복원이 안전하게 실패합니다. 원본 계정을 복구하거나 원본에서 새 백업을 만드세요.

## 셸 자동완성

```sh
# zsh
linf completions zsh > "${fpath[1]}/_linf"

# bash — 시스템별 completion 디렉터리 또는 직접 source
linf completions bash > /tmp/linf.bash
source /tmp/linf.bash

# fish
linf completions fish > ~/.config/fish/completions/linf.fish
```

## 설정과 상태 파일

설정은 TUI에서 편집하지 않습니다. `config.toml`은 의도적으로 파일 기반 설정이며, Doctor 화면은 적용된 진단 결과만 보여줍니다.

| 플랫폼 | 설정 | 상태·백업·터널 PID |
| --- | --- | --- |
| macOS | `~/Library/Application Support/local-infra/config.toml` | `~/Library/Application Support/local-infra/` |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/local-infra/config.toml` | `${XDG_STATE_HOME:-~/.local/state}/local-infra/` |

`LINF_STATE_DIR`을 설정하면 상태, 설정, 백업, PID 파일을 모두 한 디렉터리에 격리합니다. CI, 테스트, 일회성 실험에 유용합니다.

기본 `keyring` 모드는 macOS와 Linux 모두에서 로그인 키체인이나 Secret Service 대신 상태
디렉터리의 `0600` 로컬 암호화 금고(`machine.key` + `keychain.vault`)를 사용합니다. 데스크톱
세션이 없는 서버나 Hyprland 같은 Wayland 세션에서도 동일하게 동작합니다. 금고 자체를
별도 passphrase로 보호하려면 `secrets.mode = "file"`을 설정하고 시작 전에 `LINF_PASSPHRASE`를
제공하세요.

v0.4.0 이하의 Linux 빌드가 Secret Service(GNOME Keyring 등)에 저장한 값은 자동으로 옮겨지지
않습니다. 엔진 관리자 비밀번호는 실행 중인 컨테이너에서 자동 복구되고, 프로젝트 DB·버킷
자격 증명은 `linf db rotate-password`와 `linf bucket rotate-key`로 다시 발급한 뒤 `.env`를
갱신하면 됩니다.

MinIO 관리 작업에 필요한 관리자 비밀번호가 로컬 금고에 없으면, `linf`는 자신이 관리하는
컨테이너의 원래 `MINIO_ROOT_PASSWORD` 환경 변수에서 값을 복구해 금고에 다시 저장합니다.
컨테이너가 교체되었거나 해당 환경 변수가 제거된 경우에는 복구할 수 없습니다. 이 경우 필요한
데이터를 먼저 보존한 뒤 엔진과 볼륨을 삭제하고 다시 만들어야 합니다.

```toml
# config.toml
[secrets]
# keyring | file | none
mode = "keyring"

[tunnel]
keep_alive_on_exit = true
port_range_start = 15432
port_range_span = 200

[ui]
osc52 = true
reduced_motion = false
ascii = false
clipboard_clear_seconds = 45

[general]
# backup_dir = "~/Backups/local-infra"
# image_prefix = "docker.io/library"
```

## 자동화

데이터를 읽거나 조작하는 headless 명령은 `--json`을 지원합니다. bare `linf`는 TUI를 열고, `completions`는 셸 스크립트를 출력하므로 JSON 대상이 아닙니다. 스크립트에서는 사람이 읽는 표 대신 JSON과 종료 코드를 사용하세요.

```sh
linf db list --json
linf tunnel status --json
```

## 개발과 검증

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked

# Linux rootless Docker 환경에서 독립 데몬을 실행하는 E2E
scripts/e2e-local.sh
```

E2E 스크립트는 실행마다 독립된 rootless Docker 데몬과 임시 상태 디렉터리를 사용하며, 기존 Docker 데몬을 사용하지 않습니다. Linux와 rootless Docker 설정이 필요합니다. 실패한 실행의 상태는 조사를 위해 보존하며, 성공한 실행도 `KEEP=1 scripts/e2e-local.sh`로 남길 수 있습니다.

## 배포

`vX.Y.Z` annotated tag를 push하면 GitHub Actions가 검증, 플랫폼별 release archive, SHA-256 파일, GitHub Release를 생성합니다. 릴리스 전에는 다음을 확인합니다.

1. `Cargo.toml` 버전을 변경한다.
2. `cargo fmt --check`, clippy, test를 통과시킨다.
3. 사용자에게 보이는 변경 사항을 GitHub Release notes에서 검토한다.
4. `git tag -a vX.Y.Z -m "vX.Y.Z" && git push origin vX.Y.Z`를 실행한다.

crates.io publish와 Homebrew tap은 각각 crate 소유권·저장소 URL 및 tap 관리자가 정해진 뒤 별도로 추가합니다.

## License

MIT. [LICENSE](LICENSE)를 참고하세요.
