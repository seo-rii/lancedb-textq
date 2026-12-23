# TextQ 기여 가이드

[홈](README.ko.md) · [English](CONTRIBUTING.md) · **한국어**

검색 문제를 재현할 수 있는 작은 예제만으로도 큰 도움이 됩니다. 예상한 결과가 나오지 않았다면 기대한 순서와 함께 가상의 문서 몇 건을 보내 주세요. 이슈와 풀 리퀘스트는 영어 또는 한국어로 작성할 수 있습니다.

## 문제 보고하기

먼저 [기존 이슈](https://github.com/seo-rii/lancedb-textq/issues)를 확인하세요. 새로 보고할 때는 다음 중 관련된 정보를 포함해 주세요.

- 커밋이나 버전, 운영체제, Docker 또는 바이너리 실행 여부, 저장소 종류, 서버 프로세스 수
- 최소한의 인덱스 정의, 버전이 포함된 예제 문서, 요청 본문, 실제 결과와 기대한 결과. 가상 문서를 사용하고 권한은 ‘일반 독자’, ‘작성자’처럼 역할로 표현해 주세요.
- 동시 쓰기 문제라면 쓰기 순서, HTTP 상태 코드, 재시도 방식, 최종적으로 남아야 할 버전. 성능 문제라면 문서 수, 하드웨어, 예열 방법, 검색어 분포, `optimize` 실행 여부

예제와 로그에서 키, 개인정보, 프로젝트 이름, 저장소 식별자를 제거하세요. 비공개 제보는 [보안 정책](SECURITY.ko.md)을 따라 주세요.

## 로컬 개발 환경

GitHub에서 프로젝트를 포크한 뒤 `YOUR-USERNAME`을 본인의 계정명으로 바꾸고 작업 브랜치를 만듭니다. 변경 내용을 알아볼 수 있는 브랜치 이름을 사용하세요.

```sh
git clone https://github.com/YOUR-USERNAME/lancedb-textq.git
cd lancedb-textq
git switch -c fix/search-order
```

[도구 버전 파일](rust-toolchain.toml)에서 Rust 1.99.0을 지정합니다. [rustup](https://rustup.rs/), C/C++ 빌드 도구, CMake, pkg-config, OpenSSL 개발 헤더, Protocol Buffers 컴파일러(`protoc`)를 설치하세요. Debian 패키지 목록은 [Dockerfile](Dockerfile)에서 확인할 수 있습니다. 스크립트에는 Python 3.10 이상을 사용하세요. 첫 빌드에서는 Arrow, DataFusion, Lance, LanceDB를 컴파일하므로 시간과 디스크 공간이 많이 필요할 수 있습니다. 메모리가 부족하면 `CARGO_BUILD_JOBS=2`로 병렬 작업 수를 줄이세요.

```sh
rustup toolchain install 1.99.0 --profile minimal --component rustfmt --component clippy
rustup show active-toolchain
cargo check --locked --all-targets
```

다른 Rust 버전이 활성화되면 `RUSTUP_TOOLCHAIN` 환경 변수 설정을 확인하세요. `cargo +1.99.0 check --locked --all-targets`처럼 명령 하나에만 해당 버전을 지정할 수도 있습니다.

한국어 예제에 사용할 사전은 실행할 때도 그대로 쓸 경로에 설치합니다. 설치 스크립트가 절대 경로를 기록하고 압축 파일의 체크섬을 확인합니다. 저장소를 옮긴 뒤에는 새 `LANCE_LANGUAGE_MODEL_HOME`이 필요할 수 있습니다.

```sh
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export TEXTQ_URI="$PWD/data"
export LANCE_LANGUAGE_MODEL_HOME="$PWD/.models"
./scripts/install-ko-dic.sh
cargo run --locked
```

위 명령은 관리자 키만 설정한 개발 서버를 실행합니다. 바이너리는 모든 IPv4 인터페이스에서 요청을 받습니다. 신뢰할 수 있는 네트워크에서 실행하거나 루프백 주소에만 포트를 여는 [Compose 시작 가이드](README.ko.md#빠르게-시작하기)를 이용하세요. 읽기 권한은 [키와 문서 공개 범위](docs/operations.ko.md#키와-문서-공개-범위)를 참고하세요. 개발 전용 데이터 디렉터리를 사용하고 Ctrl+C로 종료합니다.

## 소스 코드 살펴보기

| 영역 | 먼저 볼 파일 |
| --- | --- |
| 프로세스, 설정, 라우팅 | [main.rs](src/main.rs), [server.rs](src/server.rs), [env.rs](src/env.rs) |
| 인증, 본문 제한, 요청 슬롯 | [auth.rs](src/auth.rs), [request.rs](src/request.rs) |
| 요청 처리 함수, 오류, 지표 | [api.rs](src/api.rs), [error.rs](src/error.rs), [metrics.rs](src/metrics.rs) |
| 인덱스와 요청 타입 | [model.rs](src/model.rs), [OpenAPI](docs/openapi.yaml) |
| 텍스트 정규화, 검색어 분류, 한국어 초성, 사전 검사 | [text.rs](src/text.rs), [설치 스크립트](scripts/install-ko-dic.sh) |
| 복합 검색, 필드 선택, 자료형별 필터 | [query.rs](src/query.rs), [filter.rs](src/filter.rs) |
| 공개 범위, 일치 조건, 결과 순서, 페이지 처리 | [search.rs](src/search.rs), [plan.rs](src/search/plan.rs), [scan.rs](src/search/scan.rs), [window.rs](src/search/window.rs) |
| 필드별 집계 | [facets.rs](src/facets.rs) |
| 자연어 검색, 벡터, 임베딩 | [natural.rs](src/natural.rs), [hybrid.rs](src/search/hybrid.rs), [ingest.rs](src/ingest.rs), [embedding.rs](src/embedding.rs) |
| 스냅샷 식별, 메모리 캐시와 Redis | [cache.rs](src/cache.rs), [캐시 설정](docs/operations.ko.md#검색-결과-캐시) |
| 키 불러오기, 저장 방식과 암호화한 객체 읽기·쓰기 | [encryption.rs](src/encryption.rs), [objects.rs](src/encryption/objects.rs), [암호화 설정](docs/operations.ko.md#저장-데이터-암호화) |
| 문서 해석, 저장하는 열, 인덱스 형식 | [document.rs](src/document.rs), [columns.rs](src/columns.rs), [schema.rs](src/schema.rs) |
| 버전 검사, 색인, 동시 커밋 | [store.rs](src/store.rs), [group.rs](src/group.rs), [commit.rs](src/commit.rs) |
| 열린 색인의 메모리 | [index_cache.rs](src/index_cache.rs), [한국어 사전](docs/operations.ko.md#바이너리-실행과-한국어-사전) |
| 인덱스 파일 일부의 메모리 | [file_cache.rs](src/file_cache.rs), [파일 캐시](docs/operations.ko.md#파일-캐시) |
| 백그라운드 최적화 | [maintenance.rs](src/maintenance.rs), [lease.rs](src/lease.rs), [queue.rs](src/queue.rs) |
| 부하 측정과 클라우드 사용량 | [benchmark.py](scripts/benchmark.py), [cloud_usage.py](scripts/cloud_usage.py) |

HTTP 요청마다 본문을 읽기 전에 한 번 인증합니다. 본문이 모두 도착하고 처리 슬롯을 확보한 뒤에 요청 처리 함수를 실행합니다. 검색은 결과 건수를 세거나 순위를 정하기 전에 접근 권한과 필터를 적용합니다. 페이지에 포함될 문서의 원문은 일치하는 행을 찾은 스냅샷에서 읽습니다. 최초 색인이 끝나기 전에 문서가 먼저 저장될 수 있습니다. 순위, 권한, 재시도, 저장소를 변경할 때 이 동작을 확인하세요.

기존 열의 저장 방식을 바꿔야 한다면 현재 형식을 수정하지 말고 `schema.rs`에 새 [인덱스 형식](docs/operations.ko.md#인덱스-형식)을 추가하세요. 이미 저장된 테이블의 의미는 그대로 유지되어야 합니다.

## 변경 사항 테스트하기

모든 풀 리퀘스트에서 [GitHub Actions](.github/workflows/ci.yml)가 기본 검사와 한국어, 암호화, Redis 선택 테스트를 실행합니다. 변경 영역을 검증하는 테스트를 직접 실행하고 실행한 항목을 알려 주세요. 기본 테스트는 임시 로컬 데이터베이스와 오프라인 Python 테스트 데이터를 사용합니다. 처음 실행할 때 Cargo가 의존성을 내려받을 수 있습니다.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo check --locked --no-default-features --all-targets
python3 -B -m unittest discover -s tests -p 'test_*.py'
```

| 변경 영역 | 권장 확인 항목 |
| --- | --- |
| 검색, 필터, 권한 | [HTTP 테스트](tests/http.rs), [복합 검색 테스트](tests/http/query.rs), [텍스트 테스트](tests/http/text.rs), [문서 테스트](tests/http/documents.rs), [필터와 집계 테스트](tests/http/general.rs)에 사례를 추가하세요. `cargo test --locked --test http`로 조회 가능한 문서, 순서, 전체 건수와 집계를 확인합니다. |
| 요청 제한, 오류, 인덱스 관리, 지표 | [운영 테스트](tests/http/operations.rs)에 사례를 추가하세요. |
| 병합 로직, 테이블 생성 | `cargo test --locked --test multi_writer`를 실행합니다. 동시 수정, 오래된 이벤트, 삭제와 재시작을 포함하세요. 프로세스 테스트는 루프백 소켓을 사용합니다. |
| 한국어 형태소 분석, 대량 검색 | 아래 선택 테스트를 실행합니다. 첫 명령에는 사전이 필요하고, 두 번째 명령은 문서 32,000건을 생성합니다. |
| 저장소 연동 | [로컬 서버 4개를 사용하는 에뮬레이터 테스트](docs/benchmark.ko.md#로컬-서버-4대)를 실행합니다. 외부 서비스 검증에는 별도의 임시 리소스를 사용하세요. |
| API 또는 가이드 | 비어 있는 인덱스에서 예제를 실행해 응답 JSON과 두 언어의 링크를 확인합니다. [OpenAPI](docs/openapi.yaml)는 실제 처리 로직과 요청·응답 형식에 맞춰 수정하세요. |

```sh
export LANCE_LANGUAGE_MODEL_HOME="$PWD/.models"
./scripts/install-ko-dic.sh
cargo test --locked --test http korean -- --ignored
cargo test --locked --test http large_index_smoke -- --ignored --nocapture
```

벤치마크 스크립트의 기본 동작은 실행 계획 출력입니다. `--execute`를 사용하기 전에 [측정 가이드](docs/benchmark.ko.md)를 확인하세요. 로컬 테스트는 클라우드 계정 없이 실행할 수 있습니다.

### 저장소 암호화 테스트

기본 [HTTP 테스트](tests/http.rs)는 HTTP 관리자 키를 교체한 뒤 암호화된 데이터베이스를 다시 열어 검색 결과와 권한을 확인합니다. 디스크에 테스트용 문자열이 평문으로 남았는지도 검사합니다. 저장소 키가 없거나 틀리면 열기를 거부하는지, 기존 평문 저장소에서 암호화를 켜려는 요청을 거부하는지도 검증합니다.

멀티파트 쓰기나 범위 읽기를 바꿨다면 아래 선택 테스트를 로컬에서 실행하세요. 합성 첨부 데이터 7.5 MiB를 기록한 뒤 암호화된 데이터베이스를 다시 열어 멀티파트 경계 앞뒤의 문서를 확인합니다.

```sh
cargo test --locked --test http encrypted_large_batch_round_trips_across_multipart_boundaries -- --ignored
```

### 선택적 Redis 테스트

`TEXTQ_TEST_REDIS_URL`에 쓰기 가능한 테스트 전용 단일 Redis 또는 Valkey 주소를 설정하세요. 아래 선택 테스트 네 개는 1분 안에 만료되는 작은 암호화 항목을 저장합니다. 라이브러리 테스트는 Redis `PTTL` 명령으로 만료를 확인합니다. `shared_redis` 필터로 실행하는 HTTP 테스트 세 개는 서버 간 변경 반영, Redis 결과의 메모리 캐시 저장, 검색어 벡터 공유, HTTP 관리자 키 교체 후에도 전용 캐시 키로 기존 결과를 읽을 수 있는지를 검증합니다. 전체 키를 조회하거나 데이터베이스를 비우지 않습니다. 예제에서는 루프백 주소에서 실행 중인 로컬 테스트 서버를 사용합니다.

```sh
export TEXTQ_TEST_REDIS_URL=redis://127.0.0.1:6379/0
cargo test --locked --lib redis_entries_expire_without_a_flush -- --ignored
cargo test --locked --test http shared_redis -- --ignored
```

순위, 정규화, 공개 범위 또는 캐시 응답 형식을 변경할 때는 [cache.rs](src/cache.rs)의 캐시 키 버전을 올리세요. 순차 배포 중에 서로 호환되지 않는 검색 결과를 재사용하는 일을 방지합니다.

## 풀 리퀘스트 보내기

1. 가능하면 풀 리퀘스트 하나에 동작 변경 한 가지를 담으세요. 기존 동작을 재현하는 회귀 테스트를 포함합니다. 저장 데이터가 달라진다면 호환성과 이전 절차에 미치는 영향을 설명하세요.
2. 문서는 영어를 기본으로 작성하고 대응하는 `.ko.md` 파일도 갱신하세요. 같은 언어의 문서로 연결되는지, 두 문서의 예제가 동일하게 동작하는지 확인하고 JSON 속성 이름은 그대로 유지합니다.
3. 변경 내용을 검토하고 `fix: preserve exact title order after filtering`과 같이 짧은 커밋 메시지를 작성하세요. 의존성 해석 결과가 바뀌면 [Cargo.lock](Cargo.lock)도 포함합니다. 로컬 데이터, 사전 파일, 환경 변수 파일, 테스트 보고서는 커밋에서 제외하세요.
4. `main`을 대상으로 풀 리퀘스트를 엽니다. 문제, 변경 사항, 검증 방법, 남은 제약을 설명해 주세요.

```sh
git diff --check
git status --short
```

기여물에는 프로젝트의 [MIT 라이선스](LICENSE)가 적용됩니다. 외부 저작물의 출처와 라이선스 조건을 유지해 주세요.
