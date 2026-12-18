# Cataly Desktop

OMP에 코딩 작업을 맡기고 변경 사항을 검토하는 네이티브 데스크톱 앱을 만들고 있습니다.

[Mac 프론트 개발](#mac에서-프론트-개발-시작하기) · [호스트 연결](#새-화면에서-호스트-연결하기) · [네이티브 IPC](#rust를-직접-호출하지-않는-네이티브-클라이언트) · [Linux 설치](#linux-로컬-설치)

## 우리가 지키는 세 가지 원칙

1. **OMP 위에 얇게.** OMP가 이미 하는 일은 다시 만들지 않습니다. Cataly는 작업을 지시하고 결과를 검토하는 화면에 집중합니다.
2. **가볍고 빠르게.** 여러 작업을 동시에 진행해도 입력과 스크롤이 부드럽도록 불필요한 연산과 메모리 사용부터 줄입니다.
3. **결정은 사용자에게.** 승인 전에 무엇이 바뀌는지 보여 주고, 연결이 끊겨 결과를 모르는 작업은 임의로 다시 실행하지 않습니다.

## 저장소 구조

| 경로 | 역할 |
| --- | --- |
| [crates/cataly-protocol](crates/cataly-protocol) | 화면과 호스트가 공유하는 요청·응답 타입과 연결 API |
| [crates/cataly-host](crates/cataly-host) | 파일 검토, 대화 기록, 복구 및 Linux에서의 OMP 실행 |
| [crates/cataly-core](crates/cataly-core) | 호스트가 사용하는 공통 처리 로직 |
| [crates/cataly-desktop](crates/cataly-desktop) | Linux용 GTK 데스크톱 앱 |
| [scripts](scripts) | 워크스페이스 의존성 검사, macOS 검증, Linux 설치 |

## 백엔드만으로 시작하기 (macOS · Linux)

저장소 루트에서 실행하세요. Rust와 Cargo만으로 실제 호스트에 연결할 수 있습니다. GTK·OMP·모델 서버·계정은 필요 없습니다. 처음에 `cargo fetch --locked`로 의존성을 받아 두면 아래 명령은 오프라인에서 실행됩니다.

```sh
cargo build --frozen -p cataly-host
cargo run --frozen -p cataly-host --example offline_review -- "$PWD/target/debug/cataly-host"
cargo run --frozen -p cataly-host --example offline_recovery -- "$PWD/target/debug/cataly-host"
cargo test --frozen -p cataly-core -p cataly-protocol -p cataly-host --tests
```

패키지 간 의존성 규칙은 `python3 scripts/check-boundaries.py`로 별도 검사합니다.

`offline_review`는 임시 폴더에 한글과 CRLF가 포함된 파일을 만들고 기준선 → 비교 → diff → 검토 자료 확인까지 진행합니다. 링크를 통한 접근을 거절하고, 파일을 다시 바꾸면 `Changed`로 거절하는지 확인합니다. `offline_recovery`는 임시 영수증으로 미결 상태와 파일별 반영 결과를 읽습니다. 두 예제 모두 종료할 때 임시 폴더를 제거하며 개인 프로젝트를 수정하지 않습니다.

### Mac에서 프론트 개발 시작하기

Apple Silicon과 Intel 모두 **Mac에서 직접** 최신 안정 Rust와 Xcode Command Line Tools로 위 명령을 실행하세요. `cargo build --workspace`는 Linux용 GTK 앱까지 포함하므로 Mac 백엔드는 `-p cataly-host`로 빌드합니다. `cataly-protocol`은 Rust 라이브러리이며 Swift 패키지나 GUI 프레임워크는 아닙니다.

의존성을 받아 둔 뒤 Rosetta를 끈 일반 사용자 터미널에서 다음 명령으로 현재 Mac의 백엔드를 검증하세요.

```sh
./scripts/check-macos.sh
```

개인 홈의 임시 폴더에 빌드하고, Mac 전용 테스트와 IPC 표본이 실제로 통과했는지 확인한 뒤 두 예제를 실행합니다. 종료 시 임시 빌드도 지웁니다. 한 아키텍처의 통과가 다른 아키텍처의 실행을 보증하지는 않습니다.

| 연결 | macOS에서 사용할 기능 |
| --- | --- |
| `HostLaunch::Files` | 창별 폴더 탐색·UTF-8 페이지, 기준선·변경 비교·검토 자료 준비와 재검증, 보관한 검토와 대화의 분기·발췌·검색·원문 복사, 저장된 허브 상태 |
| `HostLaunch::Recovery` | 영수증 목록과 상세 증거 조회. 원문·권한·작업은 복구하지 않음 |

- `HostRole::supported_here()`로 현재 빌드가 지원하는 역할을 구분하세요. Mac 기본 빌드는 `Files`·`Recovery`만 지원합니다. `Local`·`LocalHistory`는 지원하지 않습니다. 검토 자료를 확인해도 파일이나 대화가 전송되지 않습니다.
- 사용자가 선택한 실제 로컬 경로를 넘기세요. `/tmp`와 `/var`는 Mac에서 링크이므로 임시 폴더를 만들었다면 폴더의 `canonicalize()` 결과를 사용합니다. 프로젝트 안의 링크를 먼저 풀어서 우회하지 마세요. 파일명은 목록에서 받은 그대로 사용하고, 화면의 글자 수를 원문 바이트 위치로 사용하지 마세요.
- 호스트는 프로젝트가 아닌 신뢰하는 설치 위치에서 실행하세요. 호스트 경로와 상위 폴더에 다른 쓰기 주체가 없고 실행 중 교체되지 않아야 합니다. Mac의 경로·소유자·권한 검사는 코드 서명, ACL 검증 또는 실행 파일 고정을 대신하지 않습니다. 개발용 연결이며 서명된 App Sandbox 배포본 검증은 별도입니다.
- 공용 작업 폴더처럼 상위 경로에 그룹 쓰기 권한이 있으면 시작이 거절됩니다. Mac에서는 개인 홈 아래에서 `umask 022`로 빌드하세요. 별도의 빌드 위치가 필요하면 `export CARGO_TARGET_DIR="$(mktemp -d "$HOME/cataly-build.XXXXXXXX")"`로 새 폴더를 지정하고 예제의 호스트 경로도 `"$CARGO_TARGET_DIR/debug/cataly-host"`로 바꾸세요.

#### Mac에서 OMP 연결과 다중 세션 진단하기 (선택)

개발용 `macos-probe` 기능을 켜면 `HostLaunch::Engine { engine, receipt: None }`으로 `Request::Check`를 한 번 보낼 수 있습니다. Rust 클라이언트도 `cataly-protocol`의 같은 기능을 켜세요. 직접 연결한다면 `connect engine /절대/omp`로 실행합니다. [허용되지 않는 요청의 예](crates/cataly-host/tests/fixtures/engine-v2.jsonl)처럼 취소 실험·승인은 거절합니다.

```sh
./scripts/check-macos.sh --probe
# 신뢰하는 실제 OMP를 직접 지정한 경우에만 추가 진단
./scripts/check-macos.sh --probe /absolute/omp
cargo run --frozen -p cataly-host --features macos-probe -- probe /absolute/omp
```

첫 명령은 로컬 테스트 프로그램으로 격리를 확인합니다. 실제 진단에는 링크가 아닌 신뢰하는 독립 실행 파일을 지정하세요. 빈 임시 작업 폴더에서 `get_state` 응답과 종료를 확인하며 프로젝트·계정·모델 요청을 사용하지 않습니다. `Checked`는 로그인·추론·도구 실행 가능 여부를 보증하지 않습니다.

단발 CLI `probe`가 실패하면 `probe: Protocol stage=ready`처럼 실패한 단계를 표시합니다. `prepare`는 실행 경로와 임시 환경 준비, `confinement`는 격리 기동과 확인, `ready`는 시작 신호, `state`는 `get_state` 요청과 응답, `shutdown`은 남은 출력과 종료 확인입니다. 정리 여부가 불명확하면 `cleanup`이 우선합니다. 엔진 출력·경로는 표시하지 않고 자동으로 다시 실행하지 않습니다. IPC `Check`의 오류 형식은 그대로입니다.

`macos-probe`는 `connect sessions /절대/omp`와 `connect workspace /절대/omp`도 추가합니다. **실제 Mac에서 OMP 기동과 격리 동작은 아직 검증되지 않았습니다.** 각 세션은 별도 임시 홈과 격리된 프로세스를 사용합니다. `Workspace`에서는 호스트가 파일을 읽고 비교할 수 있지만 엔진에 프로젝트 경로나 본문을 전달하지 않습니다. [보조 소켓 없는 연결 예제](crates/cataly-host/tests/fixtures/workspace-v2.jsonl)를 참고하세요.

1. `OpenSession`이 반환한 ID를 저장합니다. `Opening`은 접수이며, 같은 ID가 `Ready`로 바뀌어야 기동이 확인됩니다. `HostLaunch`는 알림 전용 소켓을 제공합니다. Swift에서 직접 연결하려면 제어 소켓과 다른 익명 스트림 소켓 쌍을 만들고 호스트 쪽 끝을 표준 출력으로 전달하세요. 호스트의 제어 소켓은 블로킹 모드여야 합니다.
2. `hints: true`이면 `WatchSessions`로 현재 목록을 받고, 알림 한 바이트(`0x01`)를 받을 때마다 `WatchSessions`를 다시 호출합니다. 주기적으로 조회할 필요가 없습니다. 보조 소켓이 없어 `hints: false`이면 `Sessions`로 직접 조회하세요. `RefreshSession` 후에는 `Checking`을 거쳐 같은 ID의 `revision`이 증가했는지 확인합니다.
3. `CloseSession` 뒤 `Closed` 또는 `Lost`를 확인하고, 정리가 확인된 경우에만 해당 행 전체를 `AcknowledgeSession`으로 보냅니다. 연결을 닫으면 남은 세션도 종료합니다.

`Lost`는 해당 엔진의 유실이지 호스트와의 연결 단절이 아닙니다. 제어 연결이 유지되면 `Workspace`에서 파일 검토를 계속할 수 있습니다. `AcknowledgeSession`에 `Changed`가 오면 이전 행을 다시 보내지 말고 최신 목록에서 `cause`와 `cleanup_failed`를 확인하세요. `cleanup_failed`가 참이면 해당 행을 지우거나 새 엔진을 열 수 없습니다. [독립 소켓을 쓰는 네이티브 연결 검사](crates/cataly-host/tests/native_wire.rs)는 이 실패 경로를 실제 호스트와 대조합니다.

Mac 진단의 상한은 호스트당 4개입니다. `Memory`는 커널의 여유 페이지와 파일 기반 페이지로 추정한 시작 여력을 표시합니다. 메모리 압박 시 여력을 0으로 보고, 값을 확인할 수 없으면 새 기동을 거절합니다. 기존 세션을 재시작하지 않습니다.

이 실험은 macOS에서 폐기 예정인 `/usr/bin/sandbox-exec`에 의존합니다. 제한을 적용하지 못하면 격리 없이 다시 실행하지 않습니다. 서명한 배포 앱의 App Sandbox 검증을 대체하지 않습니다.

#### Mac에서 네이티브 모듈을 함께 배포하는 경우

[OMP 19.8.2의 로더](https://github.com/can1357/oh-my-pi/blob/v19.8.2/packages/natives/native/loader-state.js#L893-L925)는 내장 모듈을 임시 홈에 풀어 로드하려고 합니다. 진단용 격리 정책은 쓰기 가능한 홈의 코드를 실행용으로 매핑하지 않습니다. 대신 개발자가 신뢰하는 설치 폴더에 OMP와 **같은 버전·아키텍처**의 모듈을 함께 배치하고 서명한 경우에만 아래 구성을 사용하세요.

- Apple Silicon: [@oh-my-pi/pi-natives-darwin-arm64](https://registry.npmjs.org/@oh-my-pi%2fpi-natives-darwin-arm64/19.8.2)의 `pi_natives.darwin-arm64.node`
- Intel: [@oh-my-pi/pi-natives-darwin-x64](https://registry.npmjs.org/@oh-my-pi%2fpi-natives-darwin-x64/19.8.2)의 `pi_natives.darwin-x64.node`

```sh
./scripts/check-macos.sh --probe-bundled
./scripts/check-macos.sh --probe-bundled /absolute/omp
cargo build --frozen -p cataly-host --features macos-bundled-omp
```

첫 검사는 테스트 전용 엔진을 사용합니다. 두 번째는 설치된 엔진과 모듈에 현재 Mac 아키텍처가 포함되어 있는지 확인하고 `codesign --verify --strict`로 서명을 검사한 뒤 실제 진단을 수행합니다. 이 검사는 서명자의 신뢰성이나 버전 일치를 보장하지 않습니다. 모듈과 실행 파일의 출처를 직접 확인하고 다른 쓰기 주체가 없도록 보호하세요. 호스트가 모듈을 받거나 서명하지 않습니다.

`macos-bundled-omp`는 `macos-probe`를 포함하는 **호스트 전용** 기능입니다. 이 구성에서는 정확히 일치하는 모듈 파일 하나를 추가로 읽고 실행용으로 매핑할 수 있습니다. 링크·공동 쓰기 등 안전하지 않은 모듈은 거절합니다. 모듈이 없을 때에는 추가 권한 없이 기존 진단을 수행합니다. 진단 실패를 이유로 다른 설치본이나 덜 제한된 방식으로 재시도하지 않습니다.

### 새 화면에서 호스트 연결하기

macOS와 Linux 모두 화면 쪽 Rust 패키지에는 `cataly-protocol`만 필요합니다. [offline_review.rs](crates/cataly-host/examples/offline_review.rs)는 GTK 없이 실행할 수 있는 예제입니다. 같은 빌드의 신뢰하는 `cataly-host` 절대 경로를 넘기세요. 프로젝트에서 지정한 실행 파일은 사용하지 마세요.

```rust
use cataly_protocol::{HostLaunch, Reply, Request};
use std::{io, path::Path};

fn open(host: &Path, project: String) -> io::Result<Reply> {
    let mut app = HostLaunch::Files.spawn(host)?;
    let reply = app.connection.negotiate()
        .and_then(|_| app.connection.call(Request::Open { path: project }));
    let status = app.shutdown();
    let reply = reply?;
    if !status?.success() {
        return Err(io::Error::other("host exited unexpectedly"));
    }
    Ok(reply)
}
```

예제는 첫 조회 후 종료합니다. 앱에서는 호스트 하나와 연결을 유지하고, 창마다 다시 실행하지 마세요. 첫 창은 `0`, 추가 창은 `OpenWindow`가 반환한 번호로 `InWindow`에 요청을 넣습니다. 창을 닫을 때 `CloseWindow`를 보냅니다. 연결이 끊기면 창 번호·기준선·문서·커서를 모두 폐기하세요. 새 호스트에서 같은 숫자가 나와도 이전 데이터가 아닙니다.

마지막에는 작업 스레드에서 `shutdown()`으로 연결을 닫고 자식 프로세스를 회수하세요. 읽기 전용 `Files`와 `Recovery`만 종료 요청 뒤 2초가 지나도 남아 있으면 강제 종료합니다. 실행 중인 작업의 결과를 프로세스 종료 코드로 판단하지 마세요. 플랫폼의 자식 감시기를 등록했다면 소켓만 닫고 `shutdown()`이나 `wait()`로 중복 회수하지 마세요.

- `negotiate()` 또는 첫 `call()`에서 호스트 역할, 알림·예비 연결 유무, 크기와 동시 작업 한도를 확인합니다. 연결과 호출은 화면 스레드 밖에서 순서대로 처리하세요. 역할과 한도는 지원 범위이지 사용자 승인이 아닙니다.
- `Connection::call`은 JSON으로 인코딩한 요청이 32 KiB를 넘으면 요청을 전송하지 않고 `Reply::Error(Fault::TooLarge)`를 반환합니다. 연결과 다른 창의 기준선은 유지됩니다. 같은 오류는 호스트에서도 올 수 있으므로 오류 이름만으로 전송 여부를 추측하지 마세요. ID를 직접 관리하는 저수준 `cataly_protocol::call`은 전송 전 크기 초과를 `InvalidInput`으로 구분하며 이때 ID는 소비되지 않습니다.
- `files`는 파일 검토, `engine`은 단발 진단, `sessions`는 세션 관리, `workspace`는 파일 검토와 세션 관리를 담당합니다. `local`과 `local-history`만 로컬 모델 요청 및 별도 승인 후 적용을 지원합니다. 후자만 원문 보관을 허용합니다.
- `HostLaunch`가 익명 소켓을 연결합니다. 공개 포트나 별도 데몬은 없습니다. `hints: true`라면 `WatchSessions` 또는 `WatchTurns`로 처음부터 구독하세요. 보조 소켓에서 `read_session_change`를 한 번 읽은 뒤 해당 구독 요청으로 최신 상태를 다시 받습니다. 알림 자체는 완료 증거가 아닙니다.
- `Local`에서 `standby: true`로 받은 예비 소켓은 정상 연결 후 제어선을 잃었을 때만 한 번 `Connection::resume`에 넘기세요. 기존 작업 조회·중지만 가능합니다. 최초 연결 실패나 중단된 명령을 재시도하는 수단이 아닙니다.
- 기존 v2 클라이언트의 직접 실행 방식은 유지됩니다. 새 클라이언트는 호환되지 않는 호스트에 요청을 다시 보내지 않습니다. `Reply::Error`는 처리 결과이고, 통신 오류가 나면 그 연결은 끝납니다. 결과가 불명확한 작업은 영수증부터 확인하세요.

#### Rust를 직접 호출하지 않는 네이티브 클라이언트

연결 전에는 신뢰하는 호스트의 `cataly-host capabilities`를 실행해 이 빌드의 기능을 확인할 수 있습니다. 출력은 JSON 한 줄입니다. `schema`는 목록 형식(1), `protocol`은 IPC 버전(2)입니다. `roles`에서 `supported`가 참인 항목만 표시하세요. `argument`는 `connect` 뒤에 오는 역할 이름, `args`와 `optional`은 순서대로 넘길 필수·선택 인수, `wire`는 첫 프레임의 역할 이름입니다. `hints`와 `standby`는 보조 소켓 지원 여부입니다. 이 명령은 OMP를 실행하지 않습니다. 실제 연결 협상, OS 격리 확인, 사용자 승인을 대신하지 않습니다.

새 클라이언트는 `cataly-host capabilities --schema 2`로 협상 프레임 크기(`limits.opening`), 화면 원문 바이트 한도(`viewport`), 창 개수(`windows`), 세션 상한(`session_capacity`, 미지원 시 0)을 조회할 수 있습니다. 역할별 `diagnostic_policy`는 Linux의 `seccomp`·`landlock-seccomp`·`landlock-seccomp-bundled`, Mac의 `seatbelt`·`seatbelt-bundled` 또는 해당 없는 경우 `null`입니다. **빌드에 포함된 진단 방식이지 현재 작동 중인 보호나 모듈 로드 여부를 뜻하지 않습니다.** 기존 `capabilities` 출력과 IPC v2 프레임은 바뀌지 않습니다.

Swift 등에서 직접 연결한다면 아래는 **읽기 전용 v2** 계약입니다. 앱이 신뢰하는 호스트와 `socketpair(AF_UNIX, SOCK_STREAM, 0, …)` 한 쌍을 사용합니다. 자식의 표준 입력에만 한쪽을 상속하고 부모에서는 그쪽을 닫으세요. 반대쪽 하나로 송수신합니다. 표준 출력·오류 파이프에 응답이 오지 않습니다. 실행 인수는 `connect files` 또는 `connect recovery /절대/기록폴더`입니다. 환경은 비우고 작업 폴더는 `/`로 설정합니다.

각 프레임은 **4바이트 부호 없는 빅엔디언 길이 + 그만큼의 바이트**입니다. 길이에 헤더는 포함하지 않습니다. 아래는 프레임 안의 JSON 예시이며 줄바꿈으로 구분하지 않습니다. 요청마다 같은 버전과 ID의 응답을 끝까지 읽고 다음 요청을 보냅니다.

```jsonl
{"version":2,"id":0,"body":{"Connect":"Files"}}
{"version":2,"id":1,"body":{"Open":{"path":"/Users/me/Project"}}}
{"version":2,"id":2,"body":{"Preview":{"path":"notes/demo.txt"}}}
```

- ID `0`은 역할 협상 전용입니다. `role`이 요청한 `Files` 또는 `Recovery`와 일치하고 두 역할 모두 `hints`와 `standby`가 `false`인지 확인하세요. 이후 ID는 `1`부터 매번 1씩 증가합니다. `Recovery` 목록 요청은 `"body":"Recovery"`입니다.
- 협상은 512바이트, 이후 요청 JSON은 32 KiB, 응답 JSON은 192 KiB까지입니다. `body.Preview`, `body.ReviewBundle`, `body.Viewport`에는 **별도 길이 헤더가 있는 UTF-8 원문 프레임**이 바로 뒤에 옵니다. 빈 문자열도 헤더가 있습니다. 최대 128 KiB(`Viewport`는 16 KiB)이며 `ReviewBundle`은 `bytes`와 SHA-256까지 대조합니다. 원문의 `offset`은 UTF-8 바이트입니다.
- 부분 읽기·쓰기를 처리하고 길이는 할당 전에 검사하세요. `body.Error`는 작업 결과입니다. 응답 형식·ID·대상 불일치, 기한 초과, 중간 단절은 연결을 폐기하고 요청을 반복하지 않습니다. 전체 타입은 `crates/cataly-protocol/src/lib.rs`의 `Request`와 `Reply`가 기준입니다.

실제 호스트와 대조하는 표본: [파일·보조 창](crates/cataly-host/tests/fixtures/files-v2.jsonl), [영수증·상세 조회](crates/cataly-host/tests/fixtures/recovery-v2.jsonl), [대화 스크롤](crates/cataly-host/tests/fixtures/viewport-v2.jsonl). `send`와 `receive`는 각각 요청과 응답 JSON 객체, `utf8`은 뒤따르는 별도 원문입니다. `$ROOT`는 임시 프로젝트 또는 대화 파일의 절대 경로로 바꾸세요. 각 값의 **인코딩된 바이트 수**를 헤더에 넣습니다. JSONL의 바깥 키와 줄바꿈은 보내지 않습니다. `cargo test --frozen -p cataly-host --test native_wire`로 표본을 검사합니다.

`DirectoryPage`·`CloseDirectory`·`Utf16Range`는 이 버전의 호스트와 함께 사용하세요. 기존 `capabilities` 출력이나 IPC v2 번호만으로는 구버전과 구분할 수 없습니다. 앱과 같은 소스 버전에서 빌드한 호스트를 함께 배포하고, 실행 중인 연결에 시험 요청을 보내지 마세요. 구버전 호스트는 모르는 요청을 받으면 연결을 닫습니다.

#### 큰 폴더 이어 읽기

`Open`·`List`는 기존처럼 최대 256개까지만 보여 줍니다. `partial: true`인 목록 전체를 탐색하려면 기존 행에 덧붙이지 말고 `{"DirectoryPage":{"dir":"","cursor":null}}`로 첫 페이지부터 다시 표시하세요. `dir`은 선택한 프로젝트 기준 상대 경로이며 빈 문자열은 루트입니다.

- 같은 창과 `dir`에서 `next`를 다음 `cursor`로 한 번만 사용합니다. 빈 페이지도 `next`가 있으면 이어 읽을 수 있습니다. **`next: null`만 스트림의 끝**입니다. `skipped: true`는 지금까지 링크·지원하지 않는 이름이나 파일을 건너뛰었다는 뜻입니다.
- 페이지마다 최대 256개를 폴더 우선, 이름순으로 돌려줍니다. 전체 정렬이나 특정 시점의 스냅샷을 보장하지 않습니다. 변경을 감지해 `Changed`가 오면 그 목록을 폐기하고 사용자가 새로 고칠 때 처음부터 읽으세요.
- 중간에 멈출 때는 `{"CloseDirectory":{"cursor":9}}`처럼 마지막 `next`를 보내세요. 창마다 한 스트림만 유지하며, 새 탐색·`List`·프로젝트 교체·창 닫기도 이전 스트림을 해제합니다. 파일 미리보기·검토 기준선은 이어 읽는 중에도 유지됩니다.

### 기존 Cataly 허브의 상태만 확인하기 (macOS · Linux)

기존 허브가 관리하는 대화·메신저·원격 워커·예약 작업은 그 허브에 그대로 둡니다. 데스크톱 호스트는 [Cataly 0.2.25의 공개 상태 출력](https://github.com/vntrevx/Cataly/blob/d8bd2d3b171287f201518a87ce75e49d71241657/src/cli/mod.rs#L653-L724)을 **한 번 읽어 집계**합니다. 직접 허브를 찾거나 시작하지 않으며, 허브 DB·인증 정보에 접근하거나 기존 세션을 재개하지 않습니다.

```sh
host=target/debug/cataly-host
cataly status --json         | "$host" inspect-hub hub
cataly status work --json    | "$host" inspect-hub work
cataly status workers --json | "$host" inspect-hub workers
cataly status jobs --json    | "$host" inspect-hub jobs
cataly status stats --json   | "$host" inspect-hub stats
```

- `hub`는 공개 프로토콜 v1의 버전·설정 오류·OMP 진단·복구 상태, `work`는 작업 단계별 건수·승인 대기·전달 불명, `workers`는 연결 상태·실행 슬롯, `jobs`는 활성·보류·확인 필요·오류 건수, `stats`는 메모리·지연 통계를 보여 줍니다. `null`은 수치가 없다는 뜻입니다.
- 각각 **조회한 시점의 별도 사본**입니다. 실시간 연결, 실행 성공, 지금도 유효한 승인이나 전송 권한을 의미하지 않습니다. 본문·제목·경로·계정·오류 원문은 출력하지 않습니다. 입력은 최대 1 MiB, 목록은 1,024건, 표준 입력은 5초 내에 끝나야 합니다. 해석할 수 없으면 일부만 정상으로 표시하지 않고 종료 코드 `2`로 거절합니다.
- 원본 JSON에는 민감한 내용이 있을 수 있어 파이프를 권장합니다. 이미 직접 저장한 경우 `files` 연결에서만 `HubSnapshot`으로 사용자 전용 폴더(`0700`)의 일반 `.json` 파일(`0600`, 단일 링크, 절대 경로)을 지정할 수 있습니다. 새로 조회할 때마다 다시 검사합니다.

### 한 호스트에서 여러 창과 작업 사용

`Ctrl+N`으로 같은 앱에서 새 창을 엽니다. 프로젝트·파일 위치·비교 기준선·미사용 승인은 창마다 독립적입니다. 같은 호스트의 검토 결과는 다른 창에서도 볼 수 있지만, 다른 창에서 받은 문구를 붙여 넣어 작업을 승인할 수 없습니다. 별도로 시작한 프로세스나 다른 사용자에게 이 연결을 공개하지 않습니다.

기본 동시 작업 상한은 4개입니다. `--local`에 `--jobs 8`처럼 상한을 지정할 수 있습니다(1~32). 완료 후 지우지 않은 작업도 자리를 차지합니다. 상한을 높여도 메모리가 부족하면 새 작업을 거절합니다. `SetCapacity`는 작업을 열기 전에만 허용합니다. `Resources`의 예약량은 호스트가 작업을 받기 위해 배정한 예산이며 OMP·OS의 실제 메모리 사용량이나 강제 상한이 아닙니다.

새 로컬 대화와 검토는 한 번에 최대 4개씩 OMP를 시작합니다. 준비가 끝난 세션은 다음 작업의 시작을 막지 않습니다. 시작 대기도 기존 승인 기한 30초에 포함됩니다. 대기 중 중지하거나 승인이 만료되면 자동으로 보내지 않습니다.

### 로컬 모델과 여러 번 대화하기 (Linux, 터미널)

아래 로컬 모델 검토와 같은 격리 조건을 사용합니다. 신뢰하는 로컬 전용 서버로만 연결하세요. 매 질문마다 내용과 대상을 확인하고 표시된 `CHAT-ONCE` 문구를 입력해야 합니다. 이전 질문과 답변도 **같은 로컬 모델로 다시 전달**됩니다. 질문은 4 KiB 이내로 입력하세요.

```sh
records=$(mktemp -d)
cargo run --frozen -p cataly-host --example local_chat -- \
  "$PWD/target/debug/cataly-host" /absolute/sandlock /absolute/omp 11434 local-model "$records"
```

기본 대화에는 프로젝트·도구·외부 계정 접근 권한이 없습니다. OMP 프로세스는 한 대화에 최대 32턴, 대기 중에는 최대 5분 유지됩니다. 모델 입력 한도 등에 따라 먼저 종료될 수 있습니다. 기본값은 원문 비저장이며 승인과 처리 상태를 대조할 영수증만 남습니다. `Revoke`는 해당 호스트에서 신규 승인을 차단하고 실행 중인 작업의 중지를 요청합니다. 이미 일어난 변경이나 전송을 취소했다고 가정하지 않습니다.

#### 별도 승인으로 위임하고 검사하기

- `:delegate 지시문`은 현재 대화에서 마지막으로 확인한 **답변 하나**와 새 지시문만 별도의 OMP 프로세스에 보냅니다. 자식은 한 번만 응답하고 종료합니다. 도구 사용·재위임·이전 질문 열람은 허용하지 않습니다. 자식 답변을 부모 대화에 자동으로 넣지 않습니다.
- 실행 인수 끝에 `--project /절대/프로젝트`를 추가하면 `:check /절대/도구`를 쓸 수 있습니다. 예를 들어 답변 전체가 `{"action":"check-copy","paths":["note.txt"],"args":["note.txt"]}`이면 `:check /bin/cat`으로 선택한 사본을 읽을 수 있습니다. 모델은 프로그램을 선택하지 않습니다. 경로, 인수, 실행 파일, 파일 지문을 확인하고 `CHECK-ONCE`로 승인해야 실행됩니다. 실행할 프로그램과 인수의 의미를 직접 확인하세요.
- `:explain 지시문`으로 완료된 검사의 종료 코드와 출력을 새 대화에 보낼 수 있습니다. 출력에 민감한 값이 없는지 확인하세요. 검사 실행은 출력 전송 동의가 아닙니다.
- 위임·검사 해설·분기 이어쓰기는 모두 `PrepareContext`로 실제 전송할 내용을 보여 준 뒤 `OfferContext`의 `CONTEXT-ONCE` 문구로 `DecideTurn`을 한 번 승인합니다. 전송문은 128 KiB 이내여야 하며 넘치면 자르지 않고 거절합니다. Enter는 거절입니다.

#### 대화 한 턴 저장 및 분기에서 이어쓰기

`local_chat` 실행 인수 끝에 `--save-once`를 붙이면 `SAVE-ONCE` 승인 후 질문 하나와 답변을 **평문 OMP 원본**으로 보관하고 종료합니다. `--project`, `--branch`와 함께 쓸 수 없습니다. 확인된 결과의 `.jsonl`과 연결된 `.review`를 함께 보관하세요.

`--resume SESSION_UUID`는 같은 기록 폴더에서 저장한 `.review` 파일의 이름(확장자 제외)을 받습니다. 같은 포트·모델로 보낼 대화와 새 질문을 확인하고 `RESUME-ONCE`로 승인하세요. OMP 세션 ID는 유지하되 **검증한 사본에만** 한 턴을 추가합니다. 새 UUID의 `.jsonl`과 `.review`가 생기며 원본과 이전 영수증도 계속 필요합니다. 도구 없는 선형 기록만 허용합니다(기록 4 MiB, 미리보기 128 KiB, 총 32턴 이내).

`cataly-host branches /절대/기록.jsonl`로 분기 끝 ID를 찾습니다. 다음 실행 때 `local_chat` 인수 끝에 `--branch /절대/기록.jsonl 00000002`처럼 실제 ID를 지정하세요. 선택한 분기의 사용자·어시스턴트 텍스트와 새 질문을 확인한 뒤 **새 대화**로 이어갑니다. 원본을 열어 쓰거나 과거 권한·명령·설정을 복원하지 않습니다. 4 MiB 이내의 비공개 OMP v3 기록만 허용하고 누락·잘림·도구·미디어가 있는 분기나 사용자 메시지로 끝나는 분기는 거절합니다. UUID 이름의 Cataly 원본은 영수증도 대조합니다.

로컬 서버가 HTTP 401·403(인증), 402(결제), 429(한도)를 반환하면 해당 호스트의 다른 모델 작업도 중단하고 추가 전송을 막습니다. `ProviderStatus`는 서버를 호출하지 않고 로컬 대상과 보류 사유를 반환합니다. 재시작 후에도 같은 영수증 폴더의 미결 기록이나 검사 오류가 있으면 `Unresolved`로 표시하고 새 실행을 막습니다. 계정·모델 전환, 리셋 사용, 유료 요청은 지원하지 않습니다. 서버가 외부로 중계하거나 비용을 발생시키지 않는지는 직접 확인해야 합니다.

#### 임시 초안 쓰기 (OMP 19.8.1·19.8.2)

`local_chat` 끝에 다른 옵션 없이 `--draft`를 붙이고 `draft.txt`에 쓸 내용을 요청하세요. `DRAFT-ONCE`는 로컬 모델 전송 한 번만 허용합니다. OMP가 `write`를 요청하면 경로와 내용, 지문을 확인하고 `WRITE-ONCE`로 별도 승인하세요. Enter는 거절입니다. 격리된 임시 폴더의 `draft.txt`만 허용하며, 결과를 대조한 뒤 임시 폴더를 제거합니다. 프로젝트에는 쓰지 않고 도구 결과도 모델에 다시 보내지 않습니다.

`--draft --project /절대/프로젝트 --replace 상대/파일명`을 사용하면 검증된 초안으로 기존 파일 하나를 교체할 수 있습니다. 경로와 원본 내용은 모델에 보내지 않습니다. 초안 쓰기 승인과 프로젝트 반영 승인은 별개입니다. 교체할 파일, 변경 내역, 지문을 확인하고 `APPLY-ONCE`로 승인하세요. Enter를 누르거나 확인한 원본이 바뀌면 반영하지 않습니다. 파일 생성, 링크 대상 교체, 같은 초안으로 두 번 적용은 허용하지 않습니다.

여러 파일을 함께 수정하려면 `--draft --project /절대/프로젝트 --replace 첫째.txt --replace 둘째.txt --replace 셋째.txt`처럼 `--replace`를 2~4번 지정하세요. 번호는 **인수 순서**이며 모델의 호출 순서가 아닙니다. 질문에는 각 번호에 넣을 내용을 적으세요. 질문에 직접 입력한 경로나 원문은 그대로 전송됩니다.

1. `DRAFT-SET-ONCE`로 표시된 요청을 로컬 모델에 한 번 전송합니다. 모델에는 `draft-1.txt` 등 임시 이름만 자동으로 전달됩니다.
2. 임시 파일마다 대상과 내용을 확인하고 `WRITE-ONCE`를 별도로 입력합니다. 한 건이라도 거절·만료되거나 검증에 실패하면 묶음 전체를 중단하고 프로젝트에는 반영하지 않습니다.
3. 전체 변경 내역을 보고 `1,3`처럼 반영할 번호만 오름차순으로 선택하세요. Enter는 취소입니다. 선택한 파일을 다시 확인하고 `APPLY-ONCE`로 승인합니다. 교체는 파일별로 이뤄지므로 중간에 실패하면 일부만 반영될 수 있습니다. 파일별 결과와 영수증을 확인하세요. 자동으로 다시 실행하지 않습니다.

#### 반영 전에 변경안 검사하기

교체 옵션 뒤에 `--verify-with /절대/검사프로그램`을 붙이면 **선택한 변경 후 내용만** 임시 폴더에 복사해 검사합니다. 예를 들어 `--draft --project /절대/프로젝트 --replace a.txt --replace b.txt --verify-with /usr/bin/wc`에서 두 파일을 선택하면 인수는 `./a.txt`, `./b.txt`입니다. 원본과 선택하지 않은 파일은 복사하지 않습니다. 프로젝트 전체가 필요한 검사에는 적합하지 않습니다.

- 실행 파일·인수·파일 지문을 확인하고 `CHECK-EDIT-ONCE`로 한 번만 승인하세요. 출력은 로컬에서만 확인하며 모델에 자동 전송하지 않습니다.
- 검사 결과가 정상 저장되고 종료 코드가 0일 때만 같은 변경안과 같은 파일 조합에 `APPLY-ONCE`를 요청할 수 있습니다. 검사 승인은 반영 승인이 아닙니다.
- 검사 거절·실패·중단, 결과 해제, 영수증 훼손 또는 원본 변경 시 반영하지 않습니다. 검사한 파일 조합을 바꾸려면 새 검사와 승인이 필요합니다.

#### 모델 전송 중단과 결과 확인

HTTP 상태가 200이어도 스트리밍 도중 인증·결제·한도 오류가 보고되거나 로컬 전용 설정과 달리 비용이 보고되면 이후 모델 요청을 차단합니다. 전송 후 서버 연결이 끊겨 응답 종료를 확인하지 못하면 `Unresolved`로 보류합니다. 비용 보고가 없다는 사실은 무과금 증명이 아닙니다. 이미 전송한 요청을 취소하거나 결제를 되돌릴 수는 없습니다.

모델의 출력 길이 제한(`length`)으로 끝난 대화는 `TooLarge`로 표시합니다. 부분 응답은 완료된 답변으로 취급하지 않으며 파일 반영이나 자동 재전송에 쓰지 않습니다.

#### 실제 OMP 연결 점검

실제 OMP와 Sandlock으로 대화 종료와 자원 회수를 점검하려면 아래를 실행하세요. 테스트가 임시 로컬 서버에서 정해진 답변을 보내므로 모델 서버나 계정은 필요하지 않습니다. `CATALY_LIVE_CYCLES`는 4턴 대화의 반복 횟수입니다. 별도로 32턴 후 추가 요청이 거절되는지도 확인합니다.

```sh
CATALY_OMP=/absolute/omp CATALY_SANDLOCK=/absolute/sandlock CATALY_LIVE_CYCLES=2 \
  cargo test --frozen --release -p cataly-host --test live_soak -- --ignored --nocapture
```

### 스트리밍 중 선택한 범위 유지 (Linux IPC)

`WatchTurns`에서 받은 `session`과 `version`으로 `PinTurn`을 요청하면 그 창에서 선택한 끝 위치가 고정됩니다. `TurnPin` 응답의 `pin`과 `bytes`를 `TextSource::TurnPin`에 그대로 넣어 읽거나 검색하세요. 이후 덧붙인 내용은 포함되지 않습니다. 창마다 하나만 유지하며 새 선택, 응답 확정·교체, 작업 제거, 권한 철회 또는 연결 교체 후에는 이전 선택으로 읽을 수 없습니다.

- `Draft`는 수신 중인 내용, `Confirmed`는 확인한 응답, `Unconfirmed`는 결과 미확인입니다. `MissingTail`의 `from`은 보관하지 못한 첫 조각의 시작 위치(UTF-8 바이트)이며 그 뒤 원문은 알 수 없습니다.
- `partial_copy`는 기본적으로 `false`로 보내세요. 미확정·부분 응답은 사용자가 남은 부분만 복사하기로 선택한 경우에만 `true`로 지정합니다. 선택 범위는 실행·파일 반영 권한이 아닙니다. 기존 `TextSource::Turn`의 전체 복사는 확정된 응답에만 허용됩니다.

### 영수증으로 저장된 대화 전체 열기 (macOS · Linux)

마지막 답변만 보려면 `read-review`를 사용하세요. **질문과 전송했던 검토 자료까지** 열려면 아래처럼 사용자가 고른 `.review`를 지정합니다. 경로와 파일 본문 등 민감한 내용이 포함될 수 있습니다.

```sh
target/debug/cataly-host review-transcript "$records/<세션 ID>.review"
```

`{"Viewport":{"at":0}}`처럼 한 줄에 한 요청을 입력하세요. 원본과 연결된 영수증, 각 질문의 지문과 이전 대화 구간을 확인한 뒤 그 사본에서만 읽습니다. 원문을 보관하지 않았거나 기록이 달라졌으면 열지 않습니다. 누락된 부분을 구분해서 보려면 `review-excerpts`를 명시적으로 선택하고 `{"Pieces":{"first":0}}`으로 시작하세요. 두 명령 모두 분기 ID를 받지 않으며 OMP를 시작하거나 기록에 쓰지 않습니다.

프론트에서는 `Files` 연결에서 `OpenReviewTranscript { path }` 또는 `OpenReviewExcerpts { path }`를 사용합니다. 응답은 각각 기존 `Transcript`와 `Excerpts`입니다. 이어 쓴 대화의 `session`은 최초 OMP 대화 ID이며 선택한 영수증의 파일명과 다를 수 있습니다. 다시 열기에 실패해도 기존 문서는 그대로이므로 새 기록으로 표시하지 마세요. `Recovery` 연결에서는 본문을 열 수 없습니다.

### 보관한 대화의 분기 읽기

분기 ID를 모르면 `target/debug/cataly-host branches "$records/<세션 ID>.jsonl"`로 시작합니다. 본문을 출력하지 않고 파일 순서대로 분기 끝 ID(`leaf`), 경로의 항목 수(`depth`), 메시지 수(`messages`)를 최대 128건씩 보여 줍니다. 마지막 줄이 활성 분기라는 뜻은 아닙니다. 목록에는 텍스트로 열 수 없는 분기도 포함됩니다.

같은 프로세스에서 다음 페이지가 필요하면 `{"BranchPage":{"first":128}}`을 입력합니다. `{"Select":{"leaf":"00000003"}}`처럼 목록에 나온 ID를 선택하면 원본 권한과 파일 지문을 다시 확인한 뒤 아래의 텍스트 조회 모드로 넘어갑니다. 파일이 바뀌면 목록을 다시 여세요. OMP를 실행하거나 파일을 고치지 않습니다.

ID를 이미 알고 있으면 파일명 뒤에 직접 지정할 수도 있습니다.

```sh
target/debug/cataly-host transcript "$records/<세션 ID>.jsonl" 00000003
```

본인 전용 폴더의 OMP v3 텍스트 기록을 읽기 전용으로 엽니다. 분기가 여러 개면 파일명 뒤에 대상 항목 ID를 명시합니다. 메시지 사이에 임의로 개행을 넣지 않습니다. 첫 출력은 선택한 분기의 정보입니다. 아래처럼 한 줄에 명령 하나를 입력하고 입력 종료로 닫습니다.

```jsonl
{"Blocks":{"first":0}}
{"Find":{"from":0,"query":"검토"}}
{"Page":{"from":0}}
{"Copy":{"from":0,"to":6}}
```

- `{"FindPrevious":{"before":120,"query":"검토"}}`는 120바이트 지점까지 끝나는 마지막 일치를 찾습니다. `{"PreviousPage":{"before":120}}`는 그 지점 직전까지의 원문을 최대 16 KiB 반환합니다. 처음에는 열 때 받은 `bytes`를, 이어서는 직전 페이지의 시작 위치를 사용하세요.
- `{"Locate":{"at":0}}`은 해당 위치를 포함하는 메시지 번호와 원문 범위를 반환합니다. 두 메시지의 경계는 뒤 메시지에 속하고 문서 끝은 포함하지 않습니다.
- 위치는 UTF-8 바이트 단위이며 끝 위치는 포함하지 않습니다. 페이지·복사는 `[시작, 전체 바이트 수, 원문]`으로 응답합니다. 범위가 문자 중간에서 끊기거나 한 번에 128 KiB를 넘겨 복사하려 하면 거절합니다. 한번 연 내용은 고정되므로 이후 변경을 보려면 다시 엽니다.
- 입력 파일 16 MiB, 헤더를 제외한 전체 항목 65,536개, 선택한 텍스트 8 MiB·16,384개 메시지까지 허용합니다. 해석할 수 없는 메시지를 몰래 건너뛰지 않습니다.

#### 대화 스크롤 한 번에 읽기

같은 빌드의 호스트에서 `OpenTranscript` 또는 `OpenBranch`로 받은 `document`를 `TextSource::Transcript`에 사용하세요. `Text` 한 번으로 원문과 겹치는 메시지 ID·작성자·원본 범위를 함께 받습니다. 최대 16 KiB 또는 128개 메시지 중 먼저 도달한 한도에서 멈춥니다. `transcript` 터미널에서는 아래처럼 입력하면 `[메타데이터, 원문]`이 한 줄에 나옵니다.

```jsonl
{"Viewport":{"at":0}}
{"PreviousViewport":{"before":1}}
```

- `at`은 문서 끝보다 작은 바이트 위치입니다. 문자 중간에 떨어지면 해당 UTF-8 문자의 시작으로 돌아갑니다. 다음 요청은 `offset + 받은 원문 바이트 수`에서 시작하고 `total`에 도달하면 중지합니다.
- 마지막 구간부터 보려면 `before`에 전체 바이트 수를 넣습니다. 그다음에는 직전 응답의 `offset`을 사용하고 0에서 멈춥니다. `before`는 끝을 포함하지 않으며 문자 중간이면 거절합니다.
- `first`는 첫 메시지의 0부터 시작하는 번호입니다. 각 `blocks` 항목은 **전체 메시지의 문서 좌표**이므로 표시할 때만 수신 구간과 교집합을 구하세요. `cursor`는 요청 ID이지 다음 바이트 위치가 아닙니다.

#### AppKit 선택 범위를 원문에 맞추기

변환하지 않은 원문 페이지의 `NSRange`를 `Text`로 보낼 수 있습니다. 예를 들어 `offset`이 1인 `한답\r\n`에서 첫 글자 뒤부터 끝까지 선택하면 다음과 같습니다.

```jsonl
{"Utf16Range":{"offset":1,"bytes":8,"location":1,"length":3}}
{"TextRange":{"from":4,"to":9}}
```

- `offset`·`bytes`는 수신한 원문의 시작 위치와 길이(UTF-8 바이트, 최대 16 KiB), `location`·`length`는 그 페이지 안에서 센 UTF-16 단위입니다. 응답은 원문 기준 `[from, to)`입니다. 같은 `Transcript`·보이는 `Piece`·`TurnPin`에서 별도로 `Copy`를 요청하세요. `Turn`은 먼저 `PinTurn`으로 고정해야 합니다. 위치 조회로 복사 권한을 얻지는 않습니다.
- 여러 페이지에 걸치면 같은 원문에서 각 끝점을 `length: 0`으로 따로 변환하세요. UTF-8 문자나 UTF-16 서로게이트 쌍 중간은 거절합니다. 결합 문자·이모지 묶음의 경계는 UI에서 판단하세요. 개행·유니코드 정규화나 마크다운 렌더링으로 바뀐 문자열의 좌표는 사용할 수 없습니다.

### 일부만 읽을 수 있는 대화 (macOS · Linux)

`transcript`는 선택한 경로에 텍스트 외의 내용이나 [OMP의 저장 잘림 표시](https://github.com/can1357/oh-my-pi/blob/v19.7.1/packages/coding-agent/src/session/session-persistence.ts#L16-L45)가 있으면 거절합니다. 읽을 수 있는 부분만 보려면 `target/debug/cataly-host excerpts "$records/<세션 ID>.jsonl"`을 실행하세요. 경로 뒤에 끝 항목 ID를 지정하거나 `branches`에서 `{"SelectExcerpts":{"leaf":"00000003"}}`으로 선택할 수 있습니다.

- `TextOnly`는 선택한 경로에서 저장된 텍스트만 확인했다는 뜻이며 저장 전 원문과 같음을 보증하지 않습니다. 빠진 부분이 있으면 `Partial`, 그중 해석할 수 없는 종류가 있으면 `Unknown`입니다. 파일이나 선택한 메시지의 구조가 손상되면 열지 않습니다.
- `{"Pieces":{"first":0}}`으로 순서를 확인하세요. `Thinking`·`Tool`·`Media`·`Unknown`은 내용 대신 종류만 표시합니다. 텍스트 필드가 잘림 표시로 끝나면 직접 입력한 경우에도 표시 앞까지만 보여주고 `Truncated`로 구분합니다.
- `{"Read":{"index":0,"query":{"Page":{"from":0}}}}`은 0번 조각을 읽습니다. `Page`·`PreviousPage`·`Find`·`FindPrevious`·`Copy`의 UTF-8 바이트 위치는 해당 조각 기준입니다. 사용자·어시스턴트 텍스트만 읽을 수 있고 조각 경계를 넘어 검색하거나 복사할 수 없습니다. 빠진 부분을 포함해 최대 16,384개 조각까지 허용합니다.

## 로컬 프로젝트 검토 (Linux 초안)

GTK 4.10 이상과 개발 패키지(우분투: `libgtk-4-dev`, `pkg-config`)가 필요합니다.

```sh
cargo build --locked -p cataly-host -p cataly-desktop
target/debug/cataly-desktop .
```

폴더를 열어도 프로젝트 코드나 OMP를 실행하지 않습니다. 선택한 UTF-8 파일을 한 번에 최대 128 KiB씩 읽습니다. `Ctrl+F`는 현재 구간 검색, `Ctrl+Shift+C`는 현재 구간 원문 복사입니다. 파일이 바뀌면 다시 선택하세요. 폴더당 최대 256개까지 표시하며, 심볼릭 링크·다른 마운트·특수 파일·4 KiB를 넘는 줄은 열지 않습니다.

진단 버튼을 사용하려면 신뢰하는 OMP의 절대 경로를 지정하세요.

```sh
target/debug/cataly-desktop --omp "$(command -v omp)" .
```

창에서 연결 또는 취소 진단을 직접 시작할 때만 별도 임시 세션을 사용합니다. 프로젝트 본문은 이 세션으로 보내지 않습니다. 화면 없이 진단할 때는 아래 명령을 사용하세요.

### 한 창에서 변경 검토

파일을 연 뒤 **변경 검토 → 목록에 추가 → 기준선 기록**을 선택합니다. 외부에서 편집한 뒤 **비교**를 누르고 바뀐 파일 중 검토할 항목만 체크하세요. 지시문을 입력하고 **검토 자료 준비**를 누르면 전송할 원문을 확인할 수 있습니다. 기본 모드에서는 여기까지 진행하며 모델을 호출하지 않습니다.

로컬 모델로 보내려면 아래의 로컬 서버·격리 조건을 먼저 확인하세요. 영수증 폴더는 프로젝트 밖에 두고 본인만 읽고 쓸 수 있는 새 폴더를 사용합니다.

```sh
records=$(mktemp -d)
target/debug/cataly-desktop --omp /absolute/omp --local /absolute/sandlock 11434 local-model "$records" "$PWD"
```

**로컬 모델 전송 검토**를 누른 뒤 대상·세션·자료를 확인하고, 30초 안에 표시된 문구를 입력해 한 번만 승인합니다. 파일이 바뀌거나 승인이 만료되면 보내지 않습니다. **검토 결과** 탭에서 최대 4개 세션의 상태와 응답을 확인하고 각각 중지할 수 있습니다. 중지 요청은 취소 확인이 아닙니다. 응답이 확정되기 전에는 일부 텍스트가 달라질 수 있습니다. 새 작업은 새 기준선부터 시작합니다.

기본값은 원문 비저장입니다. `--local`과 함께 `--keep-history`를 지정하고 저장 위치를 확인한 뒤 승인하면, 성공한 검토의 OMP 원본 `.jsonl`을 영수증 옆에 보관합니다. 지시문·변경분·모델 응답과 OMP 메타데이터를 포함하는 **평문**입니다. **결과 지우기**는 화면에서만 제거합니다. 보관을 원하지 않으면 옵션을 사용하지 마세요.

창을 닫을 때 진행 중인 검토가 있으면 돌아가거나 중지를 요청할 수 있습니다. 기록 보관이 켜져 있고 진행 중인 모든 검토가 응답을 수신 중일 때만, 표시된 세션을 기존 기한까지 계속 받는 선택지가 나타납니다. 새 지시나 추가 호출은 허용되지 않습니다.

제어 연결만 끊기면 같은 창에서 예비 연결로 한 번 재접속합니다. 성공해도 기존 작업 조회·중지만 가능하고 미사용 승인은 폐기됩니다. 창 프로세스가 사라지면 별도로 유지하기로 한 작업 외에는 중지를 요청합니다. 새 창이 이전 프로세스에 제어권을 다시 요청하지는 않습니다.

**저장된 검토 열기**에서 `.review` 영수증을 선택하면 OMP를 실행하지 않고 세션·분기·검토 자료·파일 전체가 일치하는 응답만 읽습니다. 아래 첫 명령은 원문 없이 상태만 조회하며, 두 번째는 보관한 응답을 JSON 문자열로 출력합니다. `pending`·`unknown`·`unavailable`은 이미 처리됐을 수 있으므로 자동으로 다시 보내지 않습니다.

```sh
target/debug/cataly-host inspect-review "$records/<세션 ID>.review"
target/debug/cataly-host read-review "$records/<세션 ID>.review"
```

### 수정안 만들기와 원본 반영 (Linux)

`--local`로 실행한 창에서 파일을 열고 **변경 검토 → 목록에 추가**를 누르세요. 수정할 내용을 입력한 뒤 **수정안 요청 준비**를 선택합니다. 비교 기준선을 따로 만들 필요는 없습니다.

1. **수정안 생성**: 목록에 추가한 파일의 **전체 내용**과 지시문을 확인하고, 로컬 전송을 한 번 승인합니다. OMP에는 프로젝트 쓰기 권한이 없습니다. 모델은 파일 번호와 교체할 전체 텍스트만 제안할 수 있습니다. 경로·셸 명령을 실행하지 않습니다.
2. **검토 결과 → 수정안 비교 및 적용**: 격리된 사본에서 만든 diff를 확인하고 반영할 파일만 체크하세요. **선택한 파일 확인** 뒤 별도의 `APPLY-ONCE` 문구를 입력하고 **적용**을 눌러야 원본이 바뀝니다. 거부·만료·창 닫기·재접속은 적용 승인이 아닙니다.
3. **파일별 결과 확인**: 원본이 바뀌었거나 선택한 파일 중 하나라도 사전 검증에 실패하면 시작하지 않습니다. 여러 파일의 반영은 하나의 트랜잭션이 아닙니다. 진행 중 오류가 나면 나머지는 중지합니다. 결과가 불확실하면 표시된 백업 경로와 원본을 직접 비교하세요. 동시에 쓰는 편집기를 닫고 진행하는 것이 안전합니다.

기존 사용자 소유의 일반 UTF-8 파일만 지원합니다. 심볼릭 링크, 하드 링크, 확장 속성이 있는 파일, 그룹이나 다른 사용자가 쓸 수 있는 상위 폴더, 비공개 경로는 허용하지 않습니다. 전송할 자료, 응답과 표시할 diff는 각각 128 KiB 이내여야 합니다. 이전 기록을 열어도 적용 권한은 복구되지 않습니다.

### 선택한 파일의 사본에서 도구 한 번 실행하기 (Linux)

`check-copy`는 화면과 모델 없이 터미널에서 실행합니다. **직접 검토한 도구와 인수만** 지정하세요. 첫 세 인수는 프로젝트, 신뢰하는 ELF 실행 파일, 프로젝트 밖의 새 `.check` 영수증 파일입니다. 이어서 복사할 상대 경로를 나열하고 `--` 뒤에는 도구에 전달할 인수만 씁니다. 파일명이 `-`로 시작한다면 도구 인수에는 `./`를 붙이세요. 인수와 출력은 화면에 표시되므로 비밀값을 넣지 마세요.

```sh
records=$(mktemp -d)
target/debug/cataly-host check-copy "$PWD" /usr/bin/python3 "$records/test.check" tests/example.py -- -I -B -S tests/example.py
target/debug/cataly-host inspect-check "$records/test.check"
```

- `tests/example.py`는 실행할 프로젝트의 파일명으로 교체합니다. 도구·인수·선택 파일과 지문을 확인하고 `CHECK-ONCE` 문구를 30초 안에 직접 입력하세요. 입력을 파이프로 넘길 수 없습니다. 승인 뒤 원본이나 실행 파일이 달라지면 시작하지 않습니다.
- 임시 폴더에는 선택한 UTF-8 원문만 복사합니다(최대 16개, 합계 128 KiB). 원본과 보관 폴더를 도구에 제공하지 않습니다. 도구는 읽기 전용 사본과 자기 실행 파일·시스템 런타임 라이브러리를 읽을 수 있습니다. 경로 메타데이터까지 숨기는 기능은 아닙니다.
- 네트워크·하위 프로세스·파일 쓰기를 금지합니다. 별도 컴파일러를 실행하거나 빌드 결과를 디스크에 쓰는 작업은 이 모드에서 동작하지 않습니다. 실행 시간 8초, CPU 3초, 가상 주소 공간 256 MiB, 표준 출력과 오류를 합쳐 128 KiB로 제한합니다. 보호를 적용하지 못하면 실행하지 않습니다.
- 결과는 종료 코드와 이스케이프한 출력으로만 보여 줍니다. 사본은 폐기하며 원본 반영 기능은 없습니다. `inspect-check`는 원문 없이 확인된 종료 코드만 조회합니다. `pending` 또는 `unknown`이면 자동으로 반복하지 않습니다.

### 적용 도중 창이나 호스트가 종료된 경우

`target/debug/cataly-desktop --records "$records"`는 OMP를 실행하지 않고 이전 검토·적용·사본 검사(`.check`) 영수증의 **시작 시점 상태만** 보여 줍니다. 셸에서는 `target/debug/cataly-host inspect-records "$records"`를 사용합니다. 이 화면은 원문을 읽거나 살아 있는 작업에 연결하지 않으며 승인·중지·재실행할 수 없습니다. 보관 표시가 있어도 원문 무결성은 별도입니다. 보관에 동의한 응답은 일반 창에서 **저장된 검토 열기**로 직접 선택하세요.

일반 `--local` 창에서도 시작할 때 상태를 확인합니다. 미결 작업이 있거나 기록을 신뢰할 수 없으면 새 전송·반영을 막습니다. `PendingRecords`는 기동 시 발견한 미결 ID입니다. 기록을 지워 재시도하지 마세요. 조회는 최대 1,024개 폴더 항목으로 제한되며 초과 시 불완전한 목록을 정상으로 표시하지 않습니다.

프론트에서는 `HostLaunch::Recovery { records }`로 연 **전용 읽기 연결**에서 `Request::Recovery`로 목록을 받습니다. 선택한 행의 `session`과 `kind`를 함께 `Request::RecordDetail`에 넘기면 시작 시점의 증거를 반환합니다. 같은 세션의 검토와 반영은 별개입니다. 폴더를 다시 읽거나 경로·본문·승인 문구를 보내지 않습니다. 기록을 갱신하려면 전용 연결을 새로 여세요.

- `RecordEvidence::Review`는 검토 버전, 자료·대상 지문과 누락이 시작한 바이트 위치(있는 경우), `Check`는 검사 명세의 지문입니다. 검사 종료 코드는 행의 `RecordState::Exited`에 있습니다.
- `Apply`는 시도 ID, 비교 지문, 선택 번호와 결과입니다. `Finished`여도 성공을 뜻하지 않습니다. `indices`와 결과를 같은 순서로 대조하세요. `Unknown`은 반영 여부가 불분명하며, `NotApplied`는 앞선 문제로 건너뛴 파일입니다.
- `Busy`는 기록 중이라 상세 증거가 없고, `Missing`은 해당 조합이 목록에 없다는 뜻입니다. `Storage`이면 불완전한 목록을 정상으로 간주하지 마세요.

응답을 확인했더라도 보관에 실패했다면 재시작 후에도 별도로 표시하고 새 실행을 보류합니다. `check-copy`에도 같은 시작 검사를 적용합니다. 작업을 시작하기 전에 폴더의 남은 자리를 예약합니다. 영수증 한 자리, 원문 보관 시 추가 한 자리가 필요합니다. 실행 중 예약한 자리는 파일을 지워도 다시 쓰지 않습니다. `inspect-check`는 기존 확장자 없는 영수증도 읽을 수 있습니다.

앱이 비정상 종료되면 같은 앱의 예비 연결과 이미 수신 중인 보관 대상 응답에만 합계 최대 3초의 유예를 둡니다. 그동안 새 모델 요청은 시작하지 않습니다. 마지막 창에서 직접 중지하거나 권한을 철회하면 보관을 위한 유예를 주지 않습니다.

```sh
target/debug/cataly-host inspect-apply "$records/<세션 ID>.apply"
```

파일을 다시 쓰거나 OMP를 실행하지 않고 적용 기록만 확인합니다. `diff_sha256`은 승인한 비교 내용의 지문이며 `index`는 **수정안 비교 목록의 순서**입니다(첫 항목 `0`). 파일 이름과 본문, 승인 문구는 이 기록에 저장하지 않습니다.

- `final`은 결과가 기록됐다는 뜻입니다. `applied`는 반영 완료, `rejected`는 사전 검사 거부, `failed`는 해당 파일 실패, `not-applied`는 앞선 문제로 건너뜀입니다. 모든 선택 항목이 `applied`일 때만 종료 코드가 `0`입니다.
- `pending`·`indeterminate`·`unknown`은 반영 여부를 단정할 수 없습니다. `candidate`는 해당 파일과 같은 폴더에 남아 있을 **수 있는** 임시 이름입니다. 교체 시점에 따라 이전 내용이나 새 내용일 수 있습니다. 먼저 원본과 후보를 별도 보관해 직접 대조하세요. 자동 복원하거나 다시 적용하지 마세요.
- `busy`는 기록 중일 수 있으며 `record-missing`·`invalid`·`unavailable`은 결과의 증거가 아닙니다. 기록은 현재 파일 상태를 보증하지 않으며 같은 사용자가 변경할 수 있습니다.

### 영수증 백업·검증·복원 (macOS · Linux)

기록을 쓰는 앱과 검사를 먼저 종료하세요. 다음 명령은 OMP를 실행하거나 작업을 다시 보내지 않습니다. `records`는 기존 기록 폴더의 절대 경로입니다.

```sh
host=target/debug/cataly-host
vault=$(mktemp -d "$HOME/cataly-vault.XXXXXXXX")
"$host" backup-records "$records" "$vault/backup"
# 출력의 sha256= 뒤 64자리를 백업과 별도로 보관한 뒤 입력합니다.
read -r fingerprint
"$host" verify-records "$vault/backup" "$fingerprint"
"$host" restore-records "$vault/backup" "$fingerprint" "$vault/restored"
"$host" inspect-records "$vault/restored"
```

- 영수증만 있는 경우 그대로 사용합니다. OMP 원문을 보관했다면 세 명령 모두에서 **명령 이름 바로 뒤에 `--with-history`**를 넣어야 합니다. 예: `"$host" backup-records --with-history "$records" "$vault/backup"`. 원문에는 코드와 대화가 포함될 수 있습니다. 백업은 암호화되지 않습니다.
- 입력 폴더와 대상의 상위 폴더는 사용자 소유 `0700`, 파일은 단일 링크 `0600`이어야 합니다. 빈 폴더, 인식하지 못한 항목, 누락·변조된 원문, 사용 중인 기록은 거부합니다. 한도는 1,024개 항목, 합계 256 MiB입니다.
- 백업과 복원은 원본 밖의 **새 폴더**에만 가능합니다. 기존 폴더는 덮어쓰지 않습니다. 중단되면 남은 폴더를 정상본으로 가정하지 마세요. 백업 시 별도 보관한 지문으로 검증해야 합니다. 지문은 서명이나 원본 출처의 증명이 아닙니다.
- Mac에서 `reason=unsupported`가 나오면 기록 폴더에 Finder가 만든 `.DS_Store` 같은 다른 파일이 있는지 확인하세요. 알 수 없는 파일을 자동으로 제외하거나 삭제하지 않습니다. HFS+에서는 새 백업·복원 폴더 이름을 ASCII로 지정하세요.
- `snapshot=verified`는 사본의 무결성만 뜻합니다. `unresolved`가 0이 아니면 미결 세션이 남아 있습니다. 복원해도 승인 권한은 되살아나지 않으며 프로젝트 파일 자체를 되돌리지 않습니다.

### 선택한 파일의 변경 비교

```sh
target/debug/cataly-host review "$PWD" src/main.rs Cargo.toml
```

첫 목록이 나오면 파일을 수정하고 `compare`를 입력하세요. 다른 입력이나 입력 종료는 비교를 취소합니다. Git 기록이 아니라 명령을 시작할 때 읽은 원본과 비교합니다. 선택한 파일만 메모리에 보관하며, 프로젝트 코드나 OMP를 실행하지 않습니다.

최대 16개 상대 경로를 지정할 수 있습니다. 파일당 128 KiB, 한 줄 4 KiB까지의 UTF-8 원문을 비교합니다. 결과는 JSONL이며 `changed: null`은 양쪽을 모두 확인하지 못했다는 뜻입니다. 변경 내역은 파일당 8,192줄 및 출력 128 KiB까지 제공하고, 초과 시 잘라서 보여 주지 않고 `TooLarge`로 표시합니다. 각 파일을 읽는 동안 변경 여부를 확인하지만 여러 파일이 하나의 시점에 고정되지는 않습니다. 비교가 온전히 끝나면 종료 코드 `0`, 취소하거나 누락·오류가 있으면 `2`입니다.

### 선택한 변경분만 검토 자료로 만들기

`review` 대신 `review-bundle`을 사용하면 비교 후 검토할 파일 번호와 요청 문구를 한 줄로 입력할 수 있습니다. 번호는 첫 파일이 `0`입니다.

```json
{"indices":[0],"instruction":"오류 처리와 누락된 검사를 검토해 줘"}
```

선택한 상대 경로와 변경 내역만 `untrusted`에 넣고 지시문과 구분합니다. 자료의 UTF-8 바이트 수와 SHA-256을 함께 출력합니다. `verify`를 입력하면 선택한 파일이 그 뒤에 바뀌지 않았는지 다시 확인합니다. 변경되면 처음부터 다시 비교해야 합니다. 이 확인은 **전송 승인이 아닙니다**. OMP나 모델에 보내지 않으며 파일로 저장하지 않습니다.

지시문은 4 KiB, 자료 전체는 JSON 이스케이프를 포함해 128 KiB까지입니다. 숨김 경로·설계서·PDF·참고 자료와 변경되지 않았거나 읽지 못한 파일은 묶음에 넣을 수 없습니다. 변경 내역에는 주변 문맥과 민감한 내용이 포함될 수 있으므로 공유 전에 직접 확인하세요.

### 로컬 모델 검토 (Linux 실험 기능)

`review-local`은 외부 중계와 과금이 없는 **신뢰하는 로컬 전용 서버**가 필요합니다. 서버가 요청을 다시 외부로 보내는지는 Cataly에서 통제할 수 없습니다. 서버는 `127.0.0.1`에서 인증 없이 OpenAI 호환 `/v1/chat/completions`를 제공해야 합니다. 실행 파일은 신뢰하는 Sandlock CLI 0.9.3과 OMP 19.7.1의 절대 경로를 지정합니다.

실행 파일은 본인 또는 시스템 소유여야 합니다. 다른 사용자가 쓸 수 있는 파일, 특권이 붙은 파일, 호스트보다 넓은 그룹에 쓰기를 허용한 파일은 거부합니다. 작업 중 바이너리나 보관 폴더의 권한·소유권이 변경되면 해당 실행을 중단합니다. 실행 파일을 업데이트할 때는 진행 중인 작업을 먼저 정리하고 앱을 다시 여세요.

```sh
cargo install --locked --no-default-features --version '=0.9.3' sandlock-cli
target/debug/cataly-host review-local /absolute/sandlock /absolute/omp 11434 local-model "$PWD" src/main.rs
```

`review-bundle`과 같은 방식으로 비교하고 자료를 선택합니다. 터미널에서 내용을 확인한 다음 30초 안에 `LOCAL-ONCE`와 일회용 코드를 직접 입력해야 합니다. URL·계정·API 키는 받지 않습니다. 승인 뒤에도 선택한 파일을 다시 대조하고, OMP에는 프로젝트 폴더가 아닌 임시 홈과 선택한 검토 자료만 제공합니다. 모델의 답변은 명령으로 실행하지 않습니다.

OMP가 자체 시스템 지시문과 날짜·빈 작업 폴더 경로를 덧붙입니다. Cataly는 모델 이름과 검토 자료가 승인 내용과 일치하는 요청 한 건만 지정한 서버에 전달합니다. 모델 검색 요청과 인증 헤더는 전달하지 않으며, 리다이렉트를 따르거나 실패한 요청을 재시도하지 않습니다. 서버는 HTTP 200과 `text/event-stream`으로 응답해야 합니다.

격리된 OMP에서는 답변 본문에 같은 문구가 반복돼도 그대로 받습니다. 사용자의 OMP 설정과 추론 반복 감지는 바꾸지 않습니다. 승인한 요청을 처리하는 도중 OMP가 추가 연결을 열면 해당 턴을 거절합니다.

Landlock과 seccomp 알림을 사용하는 Sandlock 감독이 필요합니다. 다른 감독기가 이미 알림을 점유한 환경에서는 `Isolation`으로 거절될 수 있습니다. 보호를 끄거나 다른 공급자로 바꾸지 마세요. `send=not-started`는 검토 문구를 OMP에 보내지 않았다는 뜻입니다. `send=started`는 OMP에 전달을 시작했다는 뜻이며 서버 수신이나 완료를 보장하지 않습니다. `review`와 `review-bundle`은 모델 없이도 사용할 수 있습니다.

## Linux 로컬 설치

```sh
./scripts/install-linux.sh "$HOME/cataly-desktop"
```

지정한 새 폴더에 같은 소스로 빌드한 `cataly-host`와 `cataly-desktop`만 설치합니다. 기존 경로는 덮어쓰지 않습니다. 상대 경로는 명령을 실행한 폴더 기준입니다. GTK 런타임과 선택한 OMP·Sandlock은 별도 설치가 필요합니다. 이전 설치로 돌아가려면 이전 폴더의 데스크톱을 실행하세요.

## OMP 연결 진단 (Linux)

설치한 OMP의 **신뢰할 수 있는 실행 파일 절대 경로**를 지정하세요.

```sh
cargo run --locked -q -p cataly-host -- probe "$(command -v omp)"
```

임시 홈과 빈 작업 폴더에서 `rpc-ui` 세션 하나를 열고 `get_state`를 한 번 보냅니다. 새 세션 ID와 유휴 상태를 대조한 뒤 출력을 끝까지 읽고 정상 종료를 확인합니다. 진단 기한은 8초이며 실패 시 자동으로 다시 시작하지 않습니다.

사용자 프로젝트나 계정으로 접속하지 않으며, 모델에 요청을 보내지 않습니다. OMP가 새 IP 소켓을 열지 못하도록 Linux seccomp를 적용합니다. 적용할 수 없으면 실행하지 않습니다. 파일 접근까지 격리하는 샌드박스는 아니며, 연결 성공은 인증이나 작업 권한 확인을 뜻하지 않습니다.

### 여러 연결 유지 (Linux 백엔드)

`Sessions`와 `Workspace`의 세션 한도는 기본 4개입니다. 첫 작업 전에 `SetCapacity`로 1~32개를 지정할 수 있습니다. 동시에 시작하는 엔진은 최대 4개입니다. 대기 중 닫은 세션은 실행하지 않습니다. 대기는 최대 70초이며, 순서가 오면 메모리를 다시 확인하고 엔진마다 8초 안에 시작을 확인합니다. 각 세션은 별도 홈과 작업 폴더를 사용하고 하위 프로세스 생성은 차단합니다. 목록은 마지막으로 확인한 상태를 보여 주며 새로고침할 때만 OMP에 다시 묻습니다. 연결이 끊긴 세션은 자동으로 재시작하지 않습니다.

Linux `Workspace`에서 기동 순서를 기다린 진단은 메모리와 공간이 충분하면 `/dev/shm`의 개별 임시 홈을 사용합니다. OMP가 기동할 때마다 푸는 모듈의 디스크 쓰기를 줄이는 대신 세션이 살아 있는 동안 메모리를 더 씁니다. `/tmp`가 이미 메모리 파일 시스템이거나 실행이 제한된 경우, 또는 `/dev/shm`이 적합하지 않으면 기존 `/tmp`를 사용합니다.

처음에는 한 세션만 `/dev/shm`을 사용합니다. 그 세션에서 첫 상태 응답을 확인하기 전까지 나머지는 기다리지 않고 `/tmp`에서 기동합니다. 확인 전에 정상 종료하면 다음 세션에서 다시 판단합니다. `/dev/shm`에서 기동에 실패하면 같은 연결의 이후 기동은 `/tmp`를 사용합니다. 이미 실행한 요청은 재시도하지 않습니다.

호스트를 강제 종료하면 `/dev/shm/cataly-probe-*`가 재부팅까지 메모리를 점유할 수 있습니다. 직접 정리할 때는 해당 세션과 엔진이 종료된 것을 먼저 확인하세요. 로그아웃 시 공유 메모리를 정리하는 시스템에서는 로그아웃 전에 세션을 닫으세요.

**관리자가 OMP를 함께 배포하는 경우에만** `cargo build --release --frozen -p cataly-host --features linux-bundled-omp`를 선택할 수 있습니다. Linux `Workspace`에서 각 세션의 임시 홈은 그대로 분리하되, OMP가 세션마다 네이티브 모듈을 풀지 않고 설치된 파일 하나를 읽기 전용으로 사용할 수 있습니다. `Engine`, `Sessions`, 모델 실행 및 원본 변경 권한에는 영향을 주지 않습니다.

- 실행 파일은 링크 없는 절대 경로의 `omp`여야 합니다. 전용 폴더에는 이 파일과 같은 버전의 `pi_natives.linux-x64.node` 또는 `pi_natives.linux-arm64.node`만 두세요. 두 파일과 모든 상위 폴더는 root 소유이고 그룹·기타 쓰기가 금지되어야 합니다. 엔진은 그룹과 기타 사용자 모두 읽고 실행할 수 있어야 하며 모듈은 양쪽 모두 읽을 수 있어야 합니다. 예: 엔진 `0755`, 모듈 `0644`. 하드 링크나 특수 권한 비트가 있는 파일은 대상이 아닙니다.
- 호스트는 일반 사용자로 실행합니다. 조건이 맞지 않으면 모듈 접근을 추가로 허용하지 않고 기존 방식으로 시작합니다. 설치본을 선택한 뒤 격리나 기동에 실패해도 자동 재시도하지 않습니다. 호스트가 설치본을 다운로드하거나 버전·서명 일치를 보증하지 않습니다.

변경 알림을 구독하면 목록을 주기적으로 조회할 필요가 없습니다. 여러 상태가 연달아 바뀌면 알림 하나로 합치고, 알림을 받으면 최신 목록을 다시 가져옵니다. 알림 수신이 느리거나 끊겨도 조회·새로고침·종료는 계속 사용할 수 있습니다.

신뢰하는 OMP 실행 파일로 동시 기동·새로고침·종료·결과 확인을 검사하려면 아래 명령을 사용하세요. 모델에는 요청하지 않습니다. 메모리가 충분한 환경에서만 `CATALY_SESSION_COUNT`를 올리세요.

```sh
CATALY_OMP=/absolute/omp CATALY_SESSION_COUNT=2 cargo test --frozen --release -p cataly-host --test sessions -- --ignored --exact live_workspace_sessions --nocapture
```

`Memory`로 Linux 가용 메모리와 확인 가능한 cgroup v2 한도를 조회할 수 있습니다. `starting`은 대기 중인 세션과 첫 응답 확인 전에 닫히고 아직 정리되지 않은 세션도 포함합니다. 새 세션을 받을 때는 세션마다 256 MiB와 공통 여유분 64 MiB를 확보할 수 없거나 측정할 수 없으면 요청을 거절합니다. 기존 세션은 그대로 유지하며 자동 재시도하지 않습니다. 이는 시작 전 추정치로, 실제 메모리 사용량이나 운영체제의 강제 종료를 제한하지 않습니다.

닫기를 여러 번 요청해도 종료 결과는 삭제되지 않습니다. 연결 유실 시 최초 오류와 정리 실패 여부를 따로 표시합니다. 확인한 결과가 현재 기록과 일치해야 목록에서 제거하고 자리를 반환합니다. 정리가 확인되지 않으면 제거와 새 세션 시작을 차단합니다.

제어 연결이 끊기면 남은 세션을 모두 종료하며, 이 임시 목록은 저장하지 않습니다. 이 모드에서는 상태 조회만 가능하며, 프로젝트 열기·명령 실행·모델 호출은 지원하지 않습니다. 아직 데스크톱 화면에는 연결하지 않았습니다.

### 작업 공간 연결 (Linux 백엔드)

작업 공간 모드는 한 비공개 연결에서 파일 비교와 OMP 상태 조회를 제공합니다. 파일을 선택해도 엔진은 시작하지 않으며, 별도로 시작한 OMP에도 프로젝트 경로·본문·변경 내역을 보내지 않습니다. 엔진이 없거나 종료돼도 파일 비교는 계속할 수 있습니다.

이 모드의 OMP에는 Landlock ABI 5 이상의 파일 제한과 seccomp를 함께 적용합니다. 별도 임시 홈에만 파일 쓰기를 허용하고, 실행 파일·공유 라이브러리·자기 메모리 매핑 등 기동에 필요한 읽기만 추가로 허용합니다. 프로세스 내부 신호용 익명 Unix 소켓 쌍은 허용하지만 네트워크·로컬 서비스 연결과 별도 프로세스 생성은 차단합니다. 격리할 수 없으면 보호를 낮춰 재시작하지 않습니다. 파일 메타데이터까지 숨기거나 신뢰할 수 없는 실행 파일을 안전하게 만들어 주는 기능은 아닙니다.

## 취소 동작 확인 (Linux)

```sh
cargo run --locked -q -p cataly-host -- probe-cancel "$(command -v omp)"
```

터미널에 표시되는 `RUN-ONCE`와 일회용 코드를 30초 안에 그대로 입력하면 임시 폴더에서 `sleep 2`를 한 번 실행하고 즉시 취소를 요청합니다. Enter만 누르거나 다른 답을 입력하면 OMP도 시작하지 않습니다. 파이프로는 승인할 수 없습니다. 이 승인은 프로젝트 작업이나 OMP 도구의 실행 권한을 부여하지 않습니다.

명령 전송 직전에도 세션과 유효 시간을 확인합니다. 취소 요청이 접수되고 원래 명령에서 취소가 확인된 뒤 정상 종료해야 진단이 통과합니다. `send=started`와 `outcome=Unknown`이 함께 표시되면 실행됐을 수 있습니다. 연결이 끊겨도 자동으로 다시 보내지 않습니다.

### 취소 진단 중 호스트가 종료된 경우

기록이 필요하면 취소 진단에 **새 파일의 절대 경로**를 추가하세요. 경로를 생략하면 기록하지 않습니다. 본인 소유의 `0700` 폴더를 사용하고, 실행할 때마다 새 파일을 지정하세요. 기존 파일과 심볼릭 링크는 거부합니다.

```sh
dir=$(mktemp -d)
target/debug/cataly-host probe-cancel "$(command -v omp)" "$dir/check"
target/debug/cataly-host inspect-cancel "$dir/check"
```

승인 후 명령을 보내기 전에 대기 기록을 저장합니다. 기록에는 세션 ID와 진단 종류·상태만 남기고, 승인 코드·경로·명령 출력은 남기지 않습니다. `inspect-cancel`은 OMP를 실행하지 않고 읽기만 합니다.

- `not-sent`: 호스트가 명령 전송을 시작하지 않았음을 확인했습니다.
- `observed`: 확인한 명령 결과와 취소 요청 접수 여부가 별개로 표시됩니다. `verified=true`일 때만 취소 진단 전체가 통과했습니다.
- `pending` 또는 `unavailable`: 전송 여부를 확정할 수 없습니다. 이미 실행됐을 수 있으므로 자동으로 다시 보내지 않습니다.

기록은 같은 사용자에 의한 변경을 방지하는 인증 수단이 아닙니다. 전송 전 중단이 확인되고 저장·정리 오류가 없거나 취소 진단이 통과한 경우에만 조회 종료 코드가 `0`입니다. 나머지는 `2`입니다.

## 로컬 명령 결과 진단

`replay`는 OMP를 실행하지 않고 `rpc-ui` 표준 출력 기록에서 독립 `bash` 명령 하나의 결과를 확인합니다. OMP 세션 저장 파일과는 형식이 다릅니다.

```sh
cargo run --locked -q -p cataly-host -- replay sid job < crates/cataly-host/tests/fixtures/cancel.jsonl
```

`sid`는 세션 ID, `job`은 원래 `bash` 요청 ID입니다. 예제는 취소가 확인돼 `outcome=Cancelled`가 표시됩니다. 입력이 끝나면 연결은 `Disconnected`로 표시되며, 이미 확인한 결과는 유지됩니다. 저장 오류가 없더라도 저장 완료를 추정하지 않습니다.

OMP 19.7.1의 단일 연결에서 `ready` → `get_state` 응답 → 해당 명령 응답이 담긴 v1 JSONL을 사용하세요. 세션을 바꾸거나 요청 ID를 재사용한 기록, 일반 대화·다중 작업 기록은 지원하지 않습니다. 종료 코드는 성공 `0`, 실패·취소 `1`, 결과 미확인·저장 오류·잘못된 입력 `2`입니다. 실제 기록에는 경로와 명령 출력이 포함될 수 있으므로 로컬에서만 사용하세요.
