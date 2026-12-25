<div align="center">

<img src="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/logo.svg" width="96" height="96" alt="jlogtail 로고: 파일을 끝에서부터 읽는 모습">

# jlogtail

**몇 GB짜리 에이전트 기록도 다 열지 말고, 마지막 부분만 바로 보세요.**

[English](https://github.com/elfenomenokim/jlogtail/blob/main/README.md) · [설치](#설치) · [처음 쓰기](#처음-쓰기) · [참고 문서](https://github.com/elfenomenokim/jlogtail/blob/main/docs/ko/reference.md)

[![PyPI](https://img.shields.io/pypi/v/jlogtail)](https://pypi.org/project/jlogtail/) [![tests](https://github.com/elfenomenokim/jlogtail/actions/workflows/tests.yml/badge.svg)](https://github.com/elfenomenokim/jlogtail/actions/workflows/tests.yml) [![license](https://img.shields.io/github/license/elfenomenokim/jlogtail)](https://github.com/elfenomenokim/jlogtail/blob/main/LICENSE)

</div>

<p align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/demo/dark.gif">
  <img src="https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/demo/light.gif" width="900" alt="예시 대화 기록에서 마지막 두 메시지의 role과 text만 출력하는 jlogtail">
</picture>
</p>

Claude Code, Codex 같은 코딩 에이전트는 대화를 JSON Lines 파일에 한 줄씩 쌓습니다. 파일은 금세 커집니다. jlogtail은 끝에서부터 거꾸로 읽어서 최신 기록을 바로 보여 줍니다.

이럴 때 씁니다.

- 에이전트가 마지막에 뭐라고 했는지 볼 때
- 작업 중인 세션을 지켜볼 때
- 스크립트가 지난번 이후에 늘어난 줄만 읽게 할 때

## 왜 쓰나

- **큰 파일에서 빠릅니다.** 2.18GB 파일의 마지막 1,000줄을 읽는 데 5.0ms 걸렸습니다. `tail | jq`는 66.5ms, 파이썬으로 전체를 읽으면 1,395.6ms였습니다. 파일이 캐시에 올라온 상태입니다([Mac 한 대에서 10회 측정](https://github.com/elfenomenokim/jlogtail/blob/main/docs/ko/reference.md#측정)).
- **끝까지 쓰인 줄만 보여 줍니다.** 아직 쓰는 중인 줄은 뺍니다. `--follow`로 지켜보면 다 쓰인 뒤에 나옵니다.
- **줄과 항목을 명령 하나로 고릅니다.** jq 문법을 몰라도 됩니다.
- **명령이면서 파이썬 모듈입니다.** macOS, Linux, x64 Windows에서는 설치할 때 따로 컴파일할 것이 없습니다.

JSON을 복잡하게 조회하거나 화면에서 로그를 훑으려면 [jq, lnav 같은 도구가 낫습니다](https://github.com/elfenomenokim/jlogtail/blob/main/docs/ko/reference.md#다른-도구).

## 설치

[uv](https://docs.astral.sh/uv/getting-started/installation/)를 쓰면 파이썬이 없어도 알아서 받아 옵니다. uv가 이미 있으면 첫 명령은 건너뛰세요.

```sh
curl -LsSf https://astral.sh/uv/install.sh | sh
```

Windows는 PowerShell에서 이 명령을 대신 씁니다.

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://astral.sh/uv/install.ps1 | iex"
```

터미널을 새로 연 뒤 설치합니다.

```sh
uv tool install jlogtail
```

파이썬 3.9 이상이 있으면 `pipx install jlogtail`도 됩니다. 명령을 찾을 수 없다고 나오면 `uv tool update-shell`(pipx는 `pipx ensurepath`)을 실행하고 터미널을 새로 여세요.

## 처음 쓰기

**1. 위처럼 설치합니다.**

**2. 예시 기록을 받습니다.** 지어낸 메시지 세 줄입니다. Windows PowerShell에서는 `curl.exe`라고 입력하세요.

```sh
curl -sSO https://raw.githubusercontent.com/elfenomenokim/jlogtail/main/docs/demo/agents.jsonl
```

**3. 마지막 두 줄을 읽습니다.**

```sh
jlogtail agents.jsonl --lines 2 --fields "role,text"
```

```text
{"role":"assistant","text":"Checkpoint 42 finished."}
{"role":"assistant","text":"The next run is queued."}
```

**4. 내 기록을 읽어 봅니다.** 실제 대화가 그대로 출력되니 남에게 보여 주기 전에 확인하세요. macOS나 Linux에서 가장 최근 Claude Code 세션은 이렇게 봅니다.

```sh
jlogtail "$(ls -t ~/.claude/projects/*/*.jsonl | head -n 1)" --lines 50 --filter type=assistant --fields "timestamp,message.content"
```

마지막 50줄 가운데 에이전트가 쓴 줄만 골라, 도구 호출까지 JSON 그대로 보여 줍니다. 가장 최근 Codex 세션은 이렇게 봅니다.

```sh
jlogtail "$(ls -t ~/.codex/sessions/*/*/*/*.jsonl | head -n 1)" --lines 20
```

Windows에서는 기록이 `%USERPROFILE%\.claude\projects\`와 `%USERPROFILE%\.codex\sessions\` 아래에 있습니다. 파일 경로를 jlogtail에 주면 됩니다. 다른 로그도 `jlogtail app.jsonl`처럼 읽습니다. `--follow`를 붙이면 새 줄이 생길 때마다 이어서 보여 주며, Ctrl+C로 끝냅니다.

파이썬 프로젝트에서는 이렇게 씁니다.

```sh
pip install jlogtail
python -c "import jlogtail; print(jlogtail.tail('agents.jsonl', lines=2))"
```

코딩 에이전트를 쓴다면 "https://github.com/elfenomenokim/jlogtail/blob/main/AGENTS.md 를 따라 이 파일의 끝부분을 보여 줘" 뒤에 파일 경로를 붙여 시키세요. 에이전트가 읽은 내용은 모델 제공사로 전송됩니다.

## 알아 둘 것

- **대화 기록에는 비밀번호나 개인 정보가 섞일 수 있습니다.** 저장된 그대로 출력됩니다.
- **`--filter`는 `--lines`로 읽은 줄 안에서만 고릅니다**(기본 10줄). 아무것도 안 나오면 `--lines`를 늘리세요.
- **64MiB보다 큰 줄은 건너뛰고** 그 사실을 알려 줍니다. 한도는 `--max-bytes`로 바꿉니다.
- **`--follow` 중에 로그 파일이 지워지고 새로 만들어지는 경우**는 macOS에서만 확인했습니다.

[옵션, 파이썬 API, 측정, 한계](https://github.com/elfenomenokim/jlogtail/blob/main/docs/ko/reference.md) · [변경 내역](https://github.com/elfenomenokim/jlogtail/blob/main/CHANGELOG.md) · [기여하기](https://github.com/elfenomenokim/jlogtail/blob/main/CONTRIBUTING.md)

---

거대한 로그를 여는 수고를 덜었다면 별을 눌러 주세요. 다른 사람이 찾는 데 도움이 됩니다. 줄을 잘못 읽으면 [이슈로 알려 주세요](https://github.com/elfenomenokim/jlogtail/issues).

[MIT](https://github.com/elfenomenokim/jlogtail/blob/main/LICENSE)
