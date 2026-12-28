# gemini-rs

공식 gemini-cli를 ACP(`gemini --acp`)로 구동하는 Rust 터미널 클라이언트입니다.
인증과 모델 호출은 공식 CLI가 처리하며, gemini-rs는 Google 서비스에 직접
접속하지 않습니다.

모델의 **파일 읽기·검색·수정과 명령 실행은 gemini-rs가 직접 만든 Rust 도구**로
처리합니다. gemini-cli의 내장 파일·명령 도구와 시스템 프롬프트는 세션마다 끄고
바꿔 끼웁니다. 사용자의 gemini 설정 파일에 넣는 것은
[추론 강도](#추론-강도)와 [상태줄](#상태줄) 두 항목뿐입니다.

## 화면

터미널에서 `gemini-rs`를 실행하면 **gemini-cli의 화면이 그대로** 뜨고, 파일과 명령
작업만 gemini-rs의 도구가 처리합니다. 입력창, `/` 명령, `@파일`, Shift+Tab 승인
모드는 모두 gemini-cli의 것이고, 맨 아래 [상태줄](#상태줄)만 gemini-rs가 막대로
바꿔 그립니다.

- 처음 한 번 `gemini extensions link`로 gemini-rs를 extension으로 등록합니다
  (`~/.gemini/extensions/gemini-rs`). 일반 `gemini`에서는 도구를 내놓지 않습니다.
  `gemini-rs --remove-extension`으로 지웁니다.
- 승인은 gemini-cli가 묻습니다. **수정 승인 창에는 색상 diff가 없고** 도구 이름과
  바꿀 문자열만 보입니다(Ctrl-O로 펼침). auto-edit 모드에서는 `edit`, `write`를
  묻지 않고, plan 모드에서는 변경이 막힙니다.
- 승인 창에서 "Allow tool for this session"을 `run_command`에 고르면 이후의
  **모든 명령**을 묻지 않습니다. 특정 명령만 허용하려면
  [`permissions.json`의 `allow`](#허용거부-규칙)를 쓰십시오.
- 작업 디렉터리 밖과 `.env` 같은 보호 파일은 `read_outside`로만 읽으며 승인을
  묻습니다. 내장 차단 규칙과 `permissions.json`의 `deny`는 도구 안에서 적용합니다.
  `allow`에 맞는 명령은 gemini-cli의 정책 규칙으로 넘겨 묻지 않게 합니다. 이
  화면에서는 `directory`를 따로 지정한 명령과, `*` 자리에 백슬래시가 든 명령은
  규칙에 맞아도 묻습니다.
- **Esc를 누르면 실행 중인 명령과 검증을 멈춥니다.** gemini-cli는 도구에 취소를
  알리지 않으므로, gemini-cli의 대화 기록 파일을 보고 감지합니다. `background`로
  시작한 명령은 계속 돕니다.
- **되돌리기:** git 저장소에서는 파일을 바꾼 턴을 기록합니다. `gemini-rs diff`로
  마지막 턴의 변경을 보고 `gemini-rs undo`로 되돌립니다. 다시 실행하면 그 앞의
  턴을 되돌립니다(최대 20개). 화면 안에서는 `/diff`, `/undo`를 입력합니다. 모델을
  호출하지 않으며, gemini-cli는 결과 앞에 `Agent execution blocked:`를 붙여
  보여 줍니다. 그 뒤에 파일이 바뀌었으면 되돌리지 않고, 되돌린 사실은 다음 질문과
  함께 모델에게 알립니다.
- 실행 중인 명령과 `check`는 마지막 5줄을 도구 상자에 보여 줍니다(1초마다 갱신).
- **턴 뒤 검증:** `--verify <cmd>`를 주면 파일이 바뀐 턴 뒤에 실행합니다. 실패하면
  출력을 모델에게 돌려주고 다시 고치게 합니다(`--retries`, 기본 3). 승인 없이
  실행합니다.
- **yolo:** `gemini-rs -y`로 시작하거나 화면에서 Ctrl-Y로 켭니다. 모든 호출을
  묻지 않고 실행합니다. 내장 차단 규칙과 `deny`는 그대로 적용됩니다. 신뢰하지 않은
  폴더이거나 관리자가 yolo를 끈 환경에서는 gemini-cli가 거절합니다. `-y`로 시작하면
  `read`가 작업 디렉터리 밖과 보호 파일도 바로 읽고, `run_command`는 쉘이 묻는
  확인 프롬프트(`[y/N]`, `(yes/no)`, `Press Enter` 등)에 자동으로 응답합니다
  (비밀번호·토큰 등 민감한 입력 프롬프트는 자동 응답하지 않고 중단). 사용자와
  상호작용하는 `ask_user` 등 gemini-cli 팝업은 그대로 유지됩니다. gemini-cli는 모드
  전환을 알려 주지 않으므로, **`-y`로 시작한 뒤 Ctrl-Y로 yolo를 꺼도 읽기와 쉘 자동
  응답은 계속 적용됩니다.** `Ctrl-Y`로 켠 경우에는 `read_outside`를 거칩니다. `-p`와
  `--classic`에서는 `/auto`와 같습니다.
- **정체 감지(stall watchdog):** thinking 중 응답이 멈추면 상태줄에 `thinking Ns`
  → 90초 후 `stalled Ns (Esc)`를 표시하고, 기본 120초(`--stall-timeout`, `0`으로
  끄기)를 넘으면 `Esc`를 자동 주입해 취소합니다(10초 내 미취소 시 1회 재전송).
  취소 후 기본 1회(`--stall-retries`, `0`으로 끄기) 이어서 진행 프롬프트를 자동
  전송하며, 정체·복구 이력은 `~/.local/state/gemini-rs/stalls.log`에 남깁니다.
  스피너만 도는 화면은 정체로 판별하고, 실제 출력/thought 요약 변화나 키 입력 시
  타이머를 리셋합니다.
- 입력은 gemini-rs를 거쳐 gemini에 전달됩니다([한글 입력](#한글-입력)).
- `-c`, `--resume`, `--model`, `--plan`, `--on-edit`도 이 화면에 적용됩니다.
  `/review [중점]`는 [검토](#되돌리기와-리뷰)를 시키며, `/parallel`은 `--classic`에만
  있습니다.
- 되돌리기, 턴 뒤 검증, Esc 감지는 gemini-cli의 hook을 씁니다. hook이 꺼져 있으면
  동작하지 않으며, 끝낼 때 알려 줍니다.

`--classic`은 gemini-rs 자체의 줄 단위 화면입니다. `-p`와 `--parallel`도 이 방식으로
동작합니다. 아래의 "승인 정책"부터 "검증"까지는 이 방식의 설명입니다.

## 상태줄

gemini-cli의 상태줄(footer)을 아래 두 줄로 바꿔 그립니다.

```
 ~/work/app (main) │ gemini-3.8-flash (Medium)
 ctx ███░░░░░░░ 34% │ day █░░░░░░░░░ 12% (5h 30m)
```

- gemini-cli가 시스템 프롬프트를 바꿨다는 뜻으로 띄우는 `|⌐■_■|`는
  `✦ gemini-rs`로 바꿔 그립니다.
- `ctx`는 컨텍스트 사용률, `day`는 **현재 모델의 일일 사용률**입니다. 70% 이상은 주황,
  90% 이상은 빨강입니다. 모델을 바꾸면 그 모델의 값이 됩니다. Auto 모델은 pro와
  flash를 합친 값입니다. 모델별 사용량과 초기화 시각은 `/stats`에서 보십시오.
- 모델 옆의 `(Medium)`은 `gemini-3.8-flash`의 [추론 강도](#추론-강도)입니다.
  gemini-rs를 시작할 때의 설정을 읽으며, 다른 모델에는 표시하지 않습니다.
- `day` 뒤의 시간은 quota가 초기화될 때까지 남은 시간입니다. gemini-cli는 이
  시각을 상태줄에 주지 않으므로, **`/model` 창이나 `/stats model`을 한 번 열면**
  gemini-rs가 화면에서 읽어 `~/.local/state/gemini-rs/resets.json`에 저장합니다.
  그 시각이 지난 뒤에는 하루 주기로 계산하며, 다시 열면 새 값으로 바뀝니다.
  화면이 다시 그려질 때 갱신됩니다.
- gemini-cli가 quota를 알려 주지 않는 로그인 방식(API 키 등)에서는 `day -`로
  표시합니다.
- gemini-cli의 footer에 보이는 값을 읽어 그리므로, 처음 한 번
  `~/.gemini/settings.json`의 `ui.footer.items`에
  `model-name, context-used, quota, workspace, git-branch, sandbox`를 넣습니다.
  **일반 `gemini`의 상태줄에도 적용됩니다.** `ui.footer`를 이미 설정했으면 바꾸지
  않으며, 그때는 `context-used`나 `quota`를 직접 넣어야 값이 나옵니다. 주석이 있는
  파일은 고치지 않고 넣을 내용을 보여 줍니다. 고치기 전의 파일은
  `settings.json.gemini-rs.bak`에 남습니다.
- 대화상자가 떠 있거나 상태줄을 알아보지 못하면 gemini-cli의 화면을 그대로 둡니다.
  gemini-cli를 업데이트한 뒤에는 `gemini-rs doctor`로 확인하십시오.
- 끄려면 `--no-statusline`을 씁니다. `--no-relay`도 상태줄을 끕니다. `NO_COLOR`가
  있으면 색 없이 그립니다. `--classic`과 `-p`에는 해당하지 않습니다.

## 시스템 프롬프트

gemini-rs는 내장 프롬프트(`src/system.md`와 작업 규칙 `src/rules.md`)를
`GEMINI_SYSTEM_MD`로 gemini에 넘깁니다. `~/.gemini-rs/system.md`를 만들면 내장
프롬프트 **전체를 그 파일이 대신합니다.** 저장소의 `AGENTS.md`는 그 뒤에도 붙습니다.

```bash
gemini-rs prompt            # 이 디렉터리에서 실제로 보내는 프롬프트
mkdir -p ~/.gemini-rs
gemini-rs prompt --default > ~/.gemini-rs/system.md   # 내장 프롬프트에서 편집 시작
```

- `${rs}`는 도구 이름 앞부분(`mcp_grs_` 또는 `mcp_rs_`)으로 바뀝니다. `${AgentSkills}`를
  빼면 모델이 skill 목록을 받지 못하며, 시작할 때 알려 줍니다.
- 파일이 비었거나 읽을 수 없으면 내장 프롬프트로 바꾸지 않고 오류를 냅니다.
- 내장 프롬프트를 새 버전이 고쳐도 만들어 둔 파일은 그대로입니다. 기본값으로
  돌아가려면 파일을 지우십시오.
- `--gemini-tools`일 때는 이 파일을 쓰지 않습니다.

### 새 프롬프트 비교

프롬프트가 모델의 실수를 줄이는지는 실제 모델로만 알 수 있습니다. 같은 저장소에서
아래 다섯 작업을 이전 버전과 새 버전으로 실행해 비교하십시오.

| 작업 | 볼 것 |
|---|---|
| 버그의 원인만 물어보기 | 읽은 파일과 줄을 근거로 드는가, 추측을 추측이라고 하는가 |
| 작은 버그 고치기 | 실패하는 테스트를 먼저 만들고, 실행한 결과만 보고하는가 |
| 조건이 4개 이상인 요청 | 끝에서 조건을 모두 지켰는지 말하는가 |
| 오래 걸리는 빌드 시키기 | 멈추거나 빈 답으로 끝나지 않는가 |
| 분석만 요청하기 | 파일을 고치지 않는가 |

## 기본 모델

`--model`, 환경 변수 `GEMINI_MODEL`, gemini 설정의 `model.name`이 모두 없으면
`gemini-3.8-flash`로 시작합니다. 화면의 `/model`로 언제든 바꿀 수 있습니다.

## 추론 강도

gemini-cli는 `gemini-3.8-flash`를 `HIGH`로 실행합니다. gemini-rs는 처음 실행할 때
`~/.gemini/settings.json`의 `modelConfigs.customOverrides`에 `MEDIUM`을 한 번 넣고
알려 줍니다. **일반 `gemini`에도 적용됩니다.**

```bash
gemini-rs --thinking low       # low, medium, high
gemini-rs --thinking default   # gemini-rs가 넣은 항목만 지움
```

- 이 모델의 추론 설정이 이미 있으면 바꾸지 않습니다.
- 주석이 있거나 JSON으로 읽을 수 없는 파일은 고치지 않고, 넣을 내용을 보여 줍니다.
- 고치기 전의 파일은 `settings.json.gemini-rs.bak`에 남습니다.

## 한글 입력

입력기가 마지막 글자와 Enter를 한꺼번에 보내면, gemini-cli는 **마지막 글자를 빼고
전송**하거나(kitty 키보드 방식) **줄만 바꿉니다**(그 밖의 터미널). gemini-rs는
터미널과 gemini 사이에서 비ASCII 글자 바로 뒤의 Enter만 80ms 늦춰 이를 막습니다.
붙여넣은 내용은 늦추지 않습니다.

- 끄려면 `--no-relay`를 씁니다([상태줄](#상태줄)도 함께 꺼집니다). `--classic`과
  `-p`에는 해당하지 않습니다.
- 한글이 `_`로 보이면 tmux에 접속한 터미널의 로캘이 UTF-8이 아닙니다.
  `LANG`을 `C.UTF-8` 등으로 두거나 `tmux -u`로 접속하십시오.

## gemini-cli 호환성 확인

gemini-rs는 gemini-cli의 도구 이름, 정책 파일, 시스템 프롬프트 지정, extension 방식에
의존하므로 gemini-cli를 업데이트한 뒤에는 확인하십시오.

```bash
gemini-rs doctor          # --agent-path <gemini> 로 대상 지정 가능
```

설치된 gemini-cli를 임시 홈에서 가짜 모델 서버에 연결해, 모델에게 전달되는 도구와
프롬프트, skill 목록, 도구 호출 한 번, 턴 hook, `allow` 규칙을 검사합니다. `--sandbox`를 쓸 수 있으면 격리도 확인합니다. 가상
터미널에서 실제 화면을 띄워 상태줄의 막대, 실행 중인 출력의 표시, Esc 중단도 확인합니다. 로그인과 네트워크가 필요 없고
사용자의 설정은 건드리지 않습니다. `FAIL`이 있으면 종료 코드가 1이며, 고쳐질 때까지
`gemini-rs --gemini-tools`를 쓰십시오.

검사하지 못하는 것: 조직 관리자가 로그인 계정에 건 MCP·extension 차단, 화면의
승인 창, 실제 모델의 동작, `/diff`와 `/undo` 명령.

GitHub Actions(`compat.yml`)가 매주 0.74.1과 최신 gemini-cli에 같은 검사를 합니다.

## 도구

| 도구 | 하는 일 | 승인 |
|---|---|---|
| `read`, `list`, `search`, `find_files` | 줄 번호가 있는 읽기, 정규식·glob 검색(`.gitignore` 반영) | 작업 디렉터리 안은 없음. 밖이나 `.env` 등은 질문 |
| `edit`, `write` | 정확한 문자열 치환, 파일 생성. CRLF 줄 끝은 유지 | diff를 보고 승인 |
| `run_command` | 셸 명령. 기본 120초, 최대 600초. `background`면 기다리지 않음 | [자동 허용](#허용거부-규칙) 외에는 승인 |
| `process_output`, `stop_process` | 백그라운드 명령의 새 출력 확인, 중지 | 없음 |
| `check` | `--verify` 명령. 화면에서는 30분 제한 | 없음 |
| `plan` | 요구사항과 단계를 적어 두는 [작업 장부](#작업-장부와-검증) | 없음 |
| `review` | 새 읽기 전용 세션이 커밋 안 한 변경을 검토 | 없음 |
| `delegate` | 읽기 전용 서브에이전트 최대 4개 | 없음 |

- 명령은 **터미널 없이** 실행합니다. 암호나 확인을 묻는 명령은 기다리지 않고 바로
  실패하며, 편집기와 pager는 열리지 않습니다(`GIT_EDITOR`, `PAGER` 등을 지정).
  `sudo`처럼 터미널이 꼭 필요한 일은 직접 실행하십시오.
- 시간 제한에 걸리면 마지막 출력 뒤로 얼마나 조용했는지 모델에게 알립니다.
- **있는 파일을 `write`로 덮어쓰려면** 그 파일 전체를 읽었고 그 뒤에 바뀌지 않았어야
  합니다. `(rest of code ...)` 같은 생략 표시가 든 수정은 거부합니다.
- `edit`가 실패하면 공백만 다른 비슷한 줄을 줄 번호와 함께 모델에게 돌려줍니다.
- 하위 폴더의 `GEMINI.md`(없으면 `AGENTS.md`)는 그 폴더의 파일을 처음 읽거나 고칠
  때 함께 전달합니다(작업 디렉터리 밖을 가리키는 링크는 제외, 최대 32KB).
- `read`는 PNG, JPEG, GIF, WebP 이미지와 PDF도 모델에게 보여 줍니다(10MB 이하).
- 백그라운드 명령은 한 세션에 8개까지이고, 세션이 끝나면 함께 종료합니다.
- 결과는 약 3만 자에서 자릅니다. 긴 파일은 `offset`/`limit`으로 이어 읽고, 긴 명령
  출력은 끝부분을 남깁니다.
- `--on-edit <cmd>`를 주면 수정할 때마다 실행하고(60초 제한), 실패하면 출력을 그
  수정 결과에 붙여 모델이 바로 보게 합니다. 승인 없이 실행합니다.
- 검색은 `.env`, `.ssh` 같은 보호 파일과 `deny` 규칙의 파일을 건너뜁니다.
- 웹 검색, 웹 읽기, todo, skill, 사용자의 MCP 서버는 gemini-cli 것을 그대로 씁니다.
  skill을 켤 때는 승인을 묻고, skill 폴더의 파일을 읽을 때도 작업 디렉터리 밖이라
  묻습니다.
- 신뢰하지 않은 폴더이거나 관리자가 MCP를 꺼서 도구를 읽지 않으면, 알린 뒤
  gemini-cli의 내장 도구로 동작합니다. `--gemini-tools`로 처음부터 그렇게 할 수
  있습니다.

**주의:** gemini 설정이나 정책 파일에서 `run_shell_command`, `write_file` 등에 건
제한과 gemini의 도구 샌드박스는 gemini-rs의 도구에 **적용되지 않습니다.** 제한은
아래의 `permissions.json`에 두십시오.

## 설치

gemini-rs는 혼자서는 동작하지 않습니다. 로그인과 모델 호출은
공식 gemini-cli가 담당하고 gemini-rs는 그것을 `gemini --acp`로 실행합니다.

### 1. gemini-cli 설치와 로그인

Node.js 20 이상이 필요합니다. Ubuntu 22.04와 24.04의 기본 `nodejs` 패키지는
버전이 낮으므로 [Node.js 공식 안내](https://nodejs.org/en/download)나 NodeSource
저장소로 설치하십시오.

```bash
node --version                      # v20 이상인지 확인
npm install -g @google/gemini-cli   # 권한 오류가 나면: npm config set prefix ~/.npm-global
gemini                              # 한 번 실행해 로그인
```

Code Assist Enterprise는 `GOOGLE_CLOUD_PROJECT` 설정이 필요할 수 있습니다. 스냅으로
설치한 gemini 0.73.0은 ACP에 응답하지 않았습니다(npm 0.74.1에서 확인).

### 2. gemini-rs 설치 (apt)

Ubuntu 22.04 이상, amd64와 arm64를 지원합니다.

```bash
sudo curl -fsSL https://hjhun.github.io/gemini-rs/gemini-rs.gpg \
  -o /usr/share/keyrings/gemini-rs.gpg
echo "deb [signed-by=/usr/share/keyrings/gemini-rs.gpg] https://hjhun.github.io/gemini-rs stable main" \
  | sudo tee /etc/apt/sources.list.d/gemini-rs.list
sudo apt update
sudo apt install gemini-rs
gemini-rs
```

새 버전은 `sudo apt update && sudo apt install gemini-rs`(또는
`sudo apt upgrade`)로 받고, 지울 때는 `sudo apt remove gemini-rs`를 실행합니다.

### 소스에서 빌드

Rust 1.88 이상과 git이 필요합니다.

```bash
cargo install --path . --locked
```

이렇게 설치한 뒤 apt로 바꾸려면 `cargo uninstall gemini-rs`를 실행하십시오.
`~/.cargo/bin`이 PATH에서 앞서 apt로 설치한 것을 가립니다.

## 옵션

| 옵션 | 뜻 |
|---|---|
| `-p <text>` | 한 번 실행. 터미널이 아니면 모든 승인 요청을 거절 |
| `--cwd <dir>` | 작업 디렉터리 |
| `--agent-path <p>` | 사용할 gemini 실행 파일 |
| `-c`, `--resume <id>` | 이 디렉터리의 마지막 세션 또는 지정 세션 이어가기 |
| `--model <id>`, `--plan` | 모델 선택, 읽기 전용 계획 모드. 모델 기본값은 [기본 모델](#기본-모델) |
| `--thinking <level>` | [추론 강도](#추론-강도): `low`, `medium`, `high`, `default` |
| `--sandbox` | 명령을 [격리](#격리-실행)해 실행 |
| `eval` | [효과 측정](#효과-측정) |
| `--no-relay` | gemini가 터미널을 직접 읽고 씀(한글 Enter 보정과 상태줄 없음) |
| `--no-statusline` | gemini-cli의 상태줄을 그대로 둠 |
| `prompt [--default]` | [시스템 프롬프트](#시스템-프롬프트) 출력 |
| `-y`, `--yolo` | 묻지 않고 실행. 차단 규칙은 계속 적용 |
| `--verify <cmd>`, `--retries <n>` | 변경 후 통과해야 하는 명령과 수정 요청 횟수 |
| `--no-rules` | gemini-rs의 작업 규칙과 `AGENTS.md`를 붙이지 않음 |
| `--install-rules`, `--remove-rules` | 작업 규칙을 `~/.gemini/GEMINI.md`에 넣거나 뺌 |
| `--classic` | gemini-rs 자체의 줄 단위 화면 |
| `--remove-extension` | 등록한 gemini extension 제거 |
| `--gemini-tools` | gemini-cli의 도구와 시스템 프롬프트를 그대로 사용 |
| `--on-edit <cmd>` | 수정할 때마다 실행하고 실패를 모델에게 전달 |
| `--no-subagents` | 모델에게 `delegate` 도구를 주지 않음 |
| `--parallel <file>`, `--jobs <n>` | 한 줄에 한 작업씩 병렬 실행 |
| `--verbose` | gemini의 stderr 표시 |

대화 중 명령은 `/help`로 봅니다: `/model`, `/plan`, `/default`, `/auto-edit`, `/auto`, `/verify`,
`/usage`, `/diff`, `/undo`, `/review`, `/fix`, `/parallel`, `/quit`. 그 밖의 `/` 명령은 gemini로 전달합니다.
줄 끝에 `\`를 붙이면 이어 쓰고, Ctrl-C는 현재 응답을 중단합니다.

## 승인 정책

- `default` 모드에서는 `allow` 규칙(직접 정한 것과 [기본값](#허용거부-규칙))과
  읽기·검증용 자체 도구 외에는 자동 승인이 없습니다. 요청은 **차단**하거나 **사용자에게 질문**하며, 수정은
  diff를 보여 줍니다. 명령은 실행 디렉터리와 설명도 함께 보여 줍니다. 긴 diff는 `d`로 전부 봅니다.
- gemini-cli에는 항상 "이번 한 번"만 승인합니다. 명령 질문에 `a`로 답하면
  같은 디렉터리의 같은 명령을 이번 실행 동안 gemini-rs가 대신 승인합니다(차단 규칙은
  계속 적용됩니다).
- 차단: force push와 원격 브랜치 삭제, `git reset --hard`, `git clean -f`,
  광범위한 재귀 삭제, `sudo`, 장치 쓰기, 작업 디렉터리 밖이나 `.git`, `.env`,
  `.ssh`, `.gemini` 수정.
- 정책이 차단한 이유는 다음 질문과 함께 모델에 알려 줍니다.

## 권한 모드

| 모드 | 파일 수정 | 명령 실행 | 전환 |
|---|---|---|---|
| `default` | 질문 | 질문 | Shift+Tab, `/default` |
| `auto-edit` | 자동 승인 | 질문 | Shift+Tab, `/auto-edit` |
| `plan` | 불가 | 읽기 전용 | Shift+Tab, `/plan` |
| `auto` | 자동 승인 | 자동 승인 | `/auto`, `-y` |

- 입력 중에 Shift+Tab을 누르면 입력한 내용은 그대로 두고 프롬프트만 바뀝니다.
  응답이 진행 중일 때는 바뀌지 않습니다.
- 내장 차단 규칙과 `deny` 규칙은 모든 모드에 적용합니다. `allow` 규칙은
  `default`와 `auto-edit`에서 해당 명령을 묻지 않게 합니다.
- `auto`는 차단되지 않은 모든 호출(사용자 MCP 도구, 웹 요청 포함)을 확인 없이
  실행합니다. 차단 규칙은 스크립트 안의 동작을 알 수 없으므로 격리된 환경에서
  쓰십시오. 작업 폴더 밖 파일 읽기 요청은 `auto`에서도 묻습니다.
- gemini-cli는 항상 `default` 또는 `plan`이며 승인은 gemini-rs가 대신합니다.
  `--parallel` 작업은 `auto`, `auto-edit`를 물려받지 않습니다.

## 허용·거부 규칙

**묻지 않고 실행하는 기본 명령**은 읽기 전용뿐입니다: `git status`, `git diff`,
`git log`, `git show`, `ls`, `pwd`. 빌드와 테스트는 저장소의 코드를 실행하므로
묻습니다. 묻지 않기를 원하는 것만 아래처럼 `allow`에 넣으십시오.

기본 명령도 `--output`, `--no-index`, `--ext-diff`, `.env`, `.ssh`, 따옴표,
백슬래시, 절대 경로, `..`, `~`가 들어 있으면 묻습니다. 기본 명령까지 모두 묻게
하려면 `"defaults": false`를 두십시오.

```json
{
  "defaults": true,
  "allow": ["cargo test*", "make"],
  "deny": ["*flash*", "secrets/*"],
  "projects": {
    "/home/me/work/app": { "allow": ["npm test"] }
  }
}
```

- `allow`에 맞는 **명령**은 묻지 않고 실행합니다. `;`, `&`, `|`, `>`, `$` 같은 셸
  문자가 없는 단일 명령이고 작업 디렉터리 안에서 실행할 때만 적용합니다.
- `deny`는 명령과, 작업 디렉터리 기준의 읽기·수정 경로에 적용합니다. 내장 차단 규칙과
  `deny`가 `allow`보다 우선합니다.
- 저장소의 `.gemini-rs.json`은 `deny`만 쓸 수 있습니다. `allow`는 무시합니다.
- `allow`의 `*`는 인자 전체를 허용하므로 좁게 쓰십시오.

## 작업 규칙

gemini-rs는 [시스템 프롬프트](#시스템-프롬프트)에 짧은 작업 규칙(`src/rules.md`)을
붙여 보냅니다. 긴 대화를 위해 질문마다 근거와 요구사항 확인을 한 줄로 다시 알리고,
도구를 쓴 턴이 빈 답으로 끝나면 한 번 이어서 답하게 합니다. 저장소에 `GEMINI.md`가 없고 `AGENTS.md`가 있으면 그 내용도 함께
보냅니다(작업 디렉터리 밖을 가리키는 링크는 제외, 최대 32KB). `--gemini-tools`일
때는 시스템 프롬프트를 바꾸지 않고 첫 질문 앞에 붙입니다.

`gemini-rs --install-rules`는 `~/.gemini/GEMINI.md`의 표시된 구역에 규칙을 넣습니다.
**일반 `gemini`도 이 규칙을 읽습니다.** `--remove-rules`로 되돌립니다.

## 서브에이전트

모델은 `delegate` 도구로 서로 독립된 조사를 최대 4개까지 병렬 세션에 맡길 수
있습니다. 각 세션은 새 컨텍스트에서 읽기만 하고(plan 모드, 승인 요청은 모두 거절)
결과만 돌려주므로 승인 없이 실행합니다. gemini-cli의 내장 `invoke_agent`는 끕니다.
필요 없으면 `--no-subagents`로 끄십시오. 세션마다 모델 사용량이 따로 듭니다.

## 멈춤과 복구

- 턴에서 90초 동안 아무 응답이 없으면 마지막 도구 이름과 함께 알려 줍니다.
  자동으로 취소하지는 않습니다.
- 한 턴에서 같은 호출이 3번 연속 거절되거나 실패하면 턴을 취소합니다.
- 대화 중 gemini가 종료되면 다시 실행해 같은 세션을 이어갑니다. 중단된 요청은
  다시 보내지 않습니다.

## 작업 장부와 검증

- 긴 작업에서 지시가 사라지지 않도록, 사용자의 첫 요청과 최근 요청, 모델이 `plan`
  도구에 적은 요구사항과 남은 단계를 gemini-rs가 따로 보관합니다. 전체는 도구 호출
  15번마다 모델에게 다시 알립니다. 화면에서는 남은 일을 질문마다도 알리고, 기록이
  `~/.local/state/gemini-rs/ledger/`에 남아 세션을 이어가도 유지됩니다.
- 코드를 고치고 **빌드나 테스트를 하지 않은 채** 답하면 한 번 돌려보냅니다. 명령은
  평소처럼 승인을 받으며, 모델은 못 하는 이유를 말할 수도 있습니다. `cat`, `grep`
  같은 읽기 명령은 검증으로 치지 않고, `.md`, `.txt`, `.rst`, `.adoc`만 고친 턴과
  `--verify`가 있는 턴은 제외합니다.

## 격리 실행

`gemini-rs --sandbox`는 모델의 명령, `check`, `--verify`, `--on-edit`를
[bubblewrap](https://github.com/containers/bubblewrap)(`sudo apt install bubblewrap`)
안에서 실행합니다. **기본은 꺼져 있습니다.**

- 쓸 수 있는 곳은 작업 폴더와 비어 있는 `/tmp`뿐입니다. `.git/hooks`와
  `.git/config`는 읽기 전용입니다.
- 네트워크가 없고, `/run`의 소켓(docker, dbus 등)도 보이지 않습니다.
- **읽기는 막지 않습니다.** 승인 규칙도 그대로입니다.

항상 켜거나 범위를 넓히려면 `permissions.json`에 둡니다. 저장소 파일로는 바꿀 수
없습니다.

```json
{ "sandbox": { "network": true, "writable": ["~/.cargo", "~/.cache"] } }
```

빌드 캐시는 `writable`에 넣어야 쓸 수 있습니다. `sudo`가 필요한 GBS 빌드는 이 안에서
되지 않습니다. bwrap을 쓸 수 없으면 격리 없이 실행하지 않고 오류를 냅니다
(`gemini-rs doctor`가 알려 줍니다). Ubuntu 23.10 이상은 AppArmor가 막을 수 있습니다.
사용자의 MCP 서버와 skill의 명령은 격리하지 않습니다.

## 효과 측정

```bash
gemini-rs eval                      # --model <id>, --no-rules, --keep
```

임시 저장소에서 버그 수정, 분석만 하기, 조건이 여러 개인 요청, 2분 반 걸리는 명령,
긴 파일의 한 줄 수정을 시키고 통과 여부와 걸린 시간을 보여 줍니다. 버전이나 모델을
바꿔 가며 비교하십시오. **로그인한 실제 모델을 사용하고, 명령을 묻지 않고
실행합니다**(bwrap이 있으면 격리합니다). `-p` 방식을 재므로 화면 전용 동작은 포함하지
않습니다. 과제가 작아 통과했다고 실제 작업의 품질을 보장하지는 않습니다.

## 되돌리기와 리뷰

git 저장소에서는 턴 전후의 파일 상태를 기록합니다. `/diff`로 보고 `/undo`로
되돌립니다. 그 뒤에 파일이 바뀌었으면 되돌리지 않습니다. `.gitignore`에 있는
파일, 커밋, 저장소 밖의 변화는 되돌릴 수 없습니다.

`/review [중점]`는 대화를 모르는 새 세션이 커밋하지 않은 변경을 읽기 전용으로
검토합니다(`.env`, `.ssh`, `.gemini` 파일의 차이는 보내지 않습니다). `--classic`에서는
`/fix`로 그 결과를 현재 세션에 보냅니다. 화면에서는 모델이 `review` 도구로 검토를
받아 지적을 확인해 알려 줍니다. 검토마다 모델 사용량이 따로 듭니다.

## 검증

모델에게는 `check` 도구도 줍니다. `--verify`나 `/verify`의 명령을 작업 중간에 승인
없이 실행해 결과를 바로 받습니다. 호출 여부는 모델이 정합니다.

`--verify`나 `/verify`로 지정한 명령은 파일 수정이나 명령 실행이 있었던 턴 뒤에
실행합니다. 실패하면 출력을 gemini에 돌려주고 다시 수정하게 합니다. 이 명령은
저장소 설정에서 읽지 않으며 승인 없이 실행되므로, 에이전트가 고친 빌드 스크립트도
그대로 실행된다는 점에 주의하십시오.

## 병렬 작업

작업마다 `HEAD`에서 새 브랜치 `gemini-rs/*`와 git worktree
(`~/.local/state/gemini-rs/worktrees/`)를 만들고 별도 gemini를 실행합니다.
커밋하지 않은 변경은 포함되지 않습니다. 바뀐 것이 없으면 정리하고, 있으면 남깁니다.
자동 병합은 하지 않습니다.

```bash
git -C <worktree> status            # 확인
git worktree remove --force <worktree> && git branch -D <branch>   # 버리기
```

## 한계: 보안 경계가 아닙니다

- gemini-cli의 도구(웹, 사용자 MCP, `--gemini-tools`의 내장 도구)는 gemini가 **승인을
  요청한 호출만** 검사합니다. gemini 설정에서 이미 허용한 것은 묻지 않고 실행됩니다.
- 명령 검사는 실수 방지 수준입니다. 스크립트 안의 동작은 알 수 없습니다.
- 셸 명령이 작업 디렉터리 밖에 쓰는 것은 차단하지 않습니다.
- gemini-rs를 `kill -9`로 죽이면 gemini가 남을 수 있습니다.
  터미널 닫기와 일반 `kill`은 함께 종료합니다.
- 격리가 필요하면 gemini-cli의 `security.toolSandboxing`이나 컨테이너를 쓰십시오.

## 개발

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```
## 릴리스

`Cargo.toml`의 버전에 맞춰 태그 `vX.Y.Z-N`을 올리면 GitHub Actions가 deb를 만들어
릴리스에 올리고 `gh-pages`의 서명된 apt 저장소를 갱신합니다. 서명 키는 Actions
secret `APT_SIGNING_KEY`에만 있습니다.

## 라이선스

[Apache License 2.0](LICENSE). gemini-cli는 별도의 프로젝트이며 gemini-rs에
포함되지 않습니다. "Gemini"는 Google의 상표이고, gemini-rs는 Google과 관계없는
도구입니다.