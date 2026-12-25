# jlogtail 참고 문서

[README](https://github.com/elfenomenokim/jlogtail/blob/main/README.ko.md) · [English](https://github.com/elfenomenokim/jlogtail/blob/main/docs/reference.md)

## 옵션

| 옵션 | 뜻 |
|---|---|
| `--lines N`, `-n N` | 끝까지 쓰인 마지막 N줄을 읽습니다. 기본 10 |
| `--bytes N`, `-c N` | 마지막 N바이트를 읽습니다. 잘린 첫 줄은 버립니다. 읽기 시작한 곳이 줄 처음이면 남깁니다 |
| `--keep-partial-first` | 그 잘린 첫 줄을 남깁니다 |
| `--from-offset N` | 저장해 둔 바이트 위치부터 뒤쪽의 줄을 읽습니다 |
| `--end N` | 파일이 N바이트에서 끝난 것처럼 읽습니다. 마지막 줄은 N-1에서 줄바꿈이 있어야 하며 아니면 버립니다. N이 파일보다 크면 종료 코드 2입니다. `--follow`, `--from-offset`과 함께 쓸 수 없습니다 |
| `--follow`, `-f` | 새로 쓰인 줄을 계속 출력합니다. 파일이 바뀌거나 잘리면 처음부터 다시 읽습니다 |
| `--filter PATH=VALUE` | 읽은 줄 가운데 점으로 이은 경로의 값이 같은 줄만 남깁니다. 값은 JSON으로 읽을 수 있으면 JSON, 아니면 문자열입니다. JSON이 아닌 줄은 걸러집니다 |
| `--fields PATH,...` | 적은 경로만 담은 객체를 출력합니다. 숫자는 배열 위치입니다. PowerShell에서는 따옴표로 감싸세요 |
| `--poll-ms N` | `--follow`가 파일을 확인하는 간격. 기본 250ms |
| `--max-bytes N` | 한 번에 읽는 양과 덜 쓰인 줄의 메모리 한도. 기본 67108864(64MiB) |
| `--version`, `-V` | 버전 출력 |

`--lines`, `--bytes`, `--from-offset`은 서로를 대신하며 마지막에 쓴 것이 적용됩니다. 오류는 표준 오류로 출력하고 종료 코드는 2입니다.

## 늘어난 부분만 읽기

`--from-offset N`은 N바이트 뒤의 줄을 출력하고, 표준 오류에 `jlogtail: forward: {...}` 한 줄을 남깁니다. 그 안의 `new_offset`을 저장해 다음에 넘기세요. `identity_ok`가 false면 파일이 바뀌었거나, 저장한 위치보다 짧아졌거나, 읽는 중에 달라진 것입니다. 이때는 아무것도 출력하지 않으니 처음부터 다시 읽어야 합니다.

## 읽는 순서

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/diagrams/tail-flow.ko.dark.png">
  <img src="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/diagrams/tail-flow.ko.light.png" width="560" alt="jlogtail은 마지막 줄들 앞부분을 건너뛰고, 끝에서부터 거꾸로 줄을 찾아, 요청한 것만 출력하고, --follow에서는 다 쓰인 새 줄을 이어서 보여 줍니다">
</picture>

## 파이썬

`pip install jlogtail`.

- `jlogtail.tail(path, lines=10, byte_window=None, max_bytes=jlogtail.DEFAULT_MAX_BYTES, keep_partial_first=False, errors="strict", end=None, raw=False)`는 끝까지 쓰인 줄을 문자열로 돌려줍니다. 큰 줄을 건너뛰거나 읽는 양이 한도에 닿으면 `RuntimeWarning`을 냅니다. `errors`는 `"strict"`(잘못된 UTF-8은 `ValueError`), `"replace"`, `"ignore"`이며, 깨진 줄 하나가 옆 줄에 영향을 주지 않습니다. `raw=True`는 저장된 그대로의 `bytes`를 돌려줍니다.
- `jlogtail.tail_window(...)`는 같은 인자를 받아 `(meta, rows)`를 돌려줍니다. `meta`에는 `start_offset`, `end_offset`, `max_bytes`, `skipped_oversized`, `ceiling_reached`, `trailing_oversized`가 있습니다. `end=meta["start_offset"]`로 더 앞쪽을 이어 읽습니다. `blob=True`는 목록 대신 `bytes` 하나를 돌려줍니다.
- `jlogtail.read_forward(path, offset=0, ...)`는 `(meta, rows)`를 돌려줍니다. `meta["new_offset"]`을 저장하세요. 덜 쓰인 마지막 줄은 다음 호출에서 돌려줍니다.
- `jlogtail.select_native(path)`는 Codex 세션 파일의 메타데이터와 최근 메시지를 오래된 것부터 돌려줍니다. 명령으로는 `jlogtail native-history PATH`입니다.
- `jlogtail.count_newlines(path, limit)`는 앞 `limit`바이트의 줄바꿈 수를 세어 `(count, bytes_read)`를 돌려줍니다.

## 측정

Apple M5 Pro, macOS arm64에서 hyperfine으로 예열 3회 뒤 10회 측정했습니다. 대상은 2.18GB 임시 사본 하나입니다(272.9MB 대화 기록을 여덟 번 이어 붙임). 각 명령은 마지막 1,000줄을 돌려줬고, jlogtail 5.0ms, `tail | jq` 66.5ms, 파이썬 전체 읽기 1,395.6ms였습니다. [요약](https://github.com/elfenomenokim/jlogtail/blob/main/docs/bench/m5-bench.txt), [원본 출력](https://github.com/elfenomenokim/jlogtail/blob/main/docs/bench/m5-hyperfine.txt), [원본 자료](https://github.com/elfenomenokim/jlogtail/blob/main/docs/bench/m5-hyperfine.json)를 함께 둡니다. 그 파일과 그 컴퓨터에서의 결과입니다.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/diagrams/bench-results.ko.dark.png">
  <img src="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/diagrams/bench-results.ko.light.png" width="560" alt="2.18GB 파일의 마지막 1,000줄을 읽는 시간, 10회 평균: jlogtail 5.0ms, tail과 jq 66.5ms, 파이썬 전체 읽기 1,395.6ms">
</picture>

## 지원 환경과 한계

- 휠: macOS(Apple Silicon, Intel), Linux(x86_64, arm64), Windows x64. 그 밖에서는 pip가 소스로 빌드하므로 Rust가 필요합니다.
- Rust 명령만 쓰려면 저장소를 받아 `cargo install --path .`를 실행합니다. crates.io에는 없습니다.
- 자동 테스트는 Linux, macOS, Windows에서 단위 테스트와 예시 명령을 돌립니다. 읽는 중에 파일이 새로 만들어지는 경우는 macOS에서만 확인했습니다.
- `--lines`는 `--filter`보다 먼저 적용되므로, 거르면 줄이 적게 나오거나 안 나올 수 있습니다.
- `--follow`는 줄바꿈이 쓰여야 그 줄을 출력합니다.
- `--max-bytes`보다 큰 줄은 건너뛰고 알려 줍니다(파이썬에서는 경고와 `meta`의 개수).

## 다른 도구

- `tail -n 20 file.jsonl | jq .`도 끝에서부터 읽고, jq는 훨씬 복잡한 조회를 할 수 있습니다. 파일이 작거나 조회가 복잡하면 이쪽이 낫습니다.
- [lnav](https://lnav.org): 여러 로그를 시간순으로 합쳐 보고, 검색하고, SQL로 조회하는 터미널 뷰어입니다.
- [hl](https://github.com/pamburus/hl): JSON·logfmt 로그를 읽기 좋게 바꾸고 레벨과 시간으로 거릅니다.
- [claude-code-log](https://github.com/daaain/claude-code-log): Claude Code 대화 기록을 HTML이나 마크다운 페이지로 바꿉니다.
