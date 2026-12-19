# lancedb-textq

A standalone Rust search server for Korean and multilingual text. Multiple instances can share a local volume, Google Cloud Storage or S3. No embedding API is required.

한국어 제목 검색과 본문 검색을 한 API로 제공합니다. 제목은 기호, 띄어쓰기, 초성에 맞게 찾고 본문은 LanceDB의 BM25로 정렬합니다. 문서 원문과 검색 설정, 색인을 같은 Lance 테이블에 보관합니다. 서비스에 특정 애플리케이션이나 데이터베이스의 스키마가 들어 있지 않습니다.

## Docker Compose로 시작하기

Docker Compose와 `curl`, `openssl`이 필요합니다. 최초 빌드는 Rust와 LanceDB를 컴파일하고 체크섬을 확인한 한국어 사전을 이미지에 넣습니다.

```sh
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export READER_KEY="$(openssl rand -hex 32)"
export TEXTQ_SEARCH_KEYS="$(printf '[{"key":"%s","indexes":["problems"]}]' "$READER_KEY")"
docker compose up --build -d
export URL=http://127.0.0.1:8080
curl -fsS "$URL/health"
```

샘플 문제 세 개를 저장해 봅니다. 하나는 작성자만 볼 수 있는 초안입니다.

```sh
curl -fsS "$URL/indexes" \
  -H "Authorization: Bearer $TEXTQ_MASTER_KEY" \
  -H 'Content-Type: application/json' --data-binary @examples/index.json

curl -fsS "$URL/indexes/problems/documents" \
  -H "Authorization: Bearer $TEXTQ_MASTER_KEY" \
  -H 'Content-Type: application/json' --data-binary @examples/documents.json

curl -fsS "$URL/indexes/problems/search" \
  -H "Authorization: Bearer $READER_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"q":"ㄱㄹㅍ","limit":10}'
```

공개 검색 키로 `그래프 탐색` 한 건이 나옵니다. 같은 키로 `최단경로`는 `최단 경로`를, `그래프`는 제목이 일치하는 문제와 본문에서 찾은 문제를 차례로 반환합니다.

```sh
curl -fsS "$URL/multi-search" \
  -H "Authorization: Bearer $READER_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"queries":[{"index":"problems","q":"최단경로"},{"index":"problems","q":"그래프"}]}'
```

`docker compose down`으로 종료해도 데이터 볼륨은 유지됩니다. 운영 키는 비밀 관리 도구로 주입하고 브라우저에는 관리자 키를 제공하지 마세요. Compose는 기본적으로 호스트의 루프백 주소에만 수신합니다.

## API

`/health`를 제외한 요청에는 `Authorization: Bearer <key>`가 필요합니다. 본문은 JSON입니다.

| 메서드 | 경로 | 권한 및 동작 |
| --- | --- | --- |
| GET | `/health` | 프로세스 상태 확인 |
| POST | `/indexes` | 관리자 · [인덱스 정의](examples/index.json) 생성 |
| GET | `/indexes/{index}` | 관리자 · 현재 정의 읽기 |
| POST | `/indexes/{index}/documents` | 관리자 · [문서 배치](examples/documents.json) 전체 교체 또는 삽입 |
| DELETE | `/indexes/{index}/documents/{id}?version=2` | 관리자 · 해당 ID의 삭제 버전 기록 |
| POST | `/indexes/{index}/optimize` | 관리자 · 파일 병합과 색인 갱신 |
| POST | `/indexes/{index}/search` | 검색 · 한 인덱스 조회 |
| POST | `/multi-search` | 검색 · 1~10개의 질의를 입력 순서로 실행 |

### 인덱스와 권한

- `name`은 `[a-z][a-z0-9_-]{0,63}` 형식입니다. 인덱스마다 독립된 테이블을 만듭니다. 같은 이름으로 다시 만들면 HTTP 409입니다.
- `primaryKey`의 기본값은 `id`입니다. 값은 비어 있지 않은 문자열 또는 정수입니다. 숫자 `123`과 문자열 `"123"`은 같은 키입니다. `numberField`를 지정하면 숫자를 검색할 때 해당 번호를 맨 앞으로 보냅니다.
- `searchableAttributes`는 1~8개입니다. `substring`은 임의 부분 문자열과 공백으로 구분한 단어들의 AND 조건을 지원합니다. `ignoreSpaces`와 `koreanInitials`로 공백 제거와 초성 검색을 켤 수 있습니다. `fulltext`는 기본 `simple` 또는 `ko-dic` 토크나이저를 사용합니다. 검색 필드는 문자열이어야 합니다. 누락된 필드는 빈 문자열로 처리합니다.
- `access`를 생략하면 해당 인덱스의 검색 키로 모든 활성 문서를 볼 수 있습니다. 지정하면 `publicField`의 값이 `true`이거나 키의 `subject`와 `ownerField` 값이 일치해야 합니다. 공개 필드가 없으면 비공개로 간주합니다. 관리자는 비공개 문서도 볼 수 있습니다.
- 허용된 문서는 원문 필드가 모두 반환됩니다. 비밀번호나 비공개 연락처처럼 다른 접근 정책이 필요한 필드는 별도 인덱스로 분리하고 허용된 키만 연결하세요. 동적 사용자 권한이 필요한 경우 신뢰하는 백엔드에서 키를 관리하세요.
- 설정은 생성 후 고정됩니다. 변경하려면 새 이름으로 인덱스를 만들고 원본에서 다시 적재한 뒤 클라이언트와 검색 키의 대상을 전환하세요.

### 변경 이벤트

한 요청에 1~1,000개의 문서를 넣을 수 있습니다. 요청 본문 한도는 8 MiB입니다. 각 문서에 `_version`으로 양의 부호 있는 64비트 정수를 지정합니다. ID마다 증가하는 원본의 변경 순번을 사용하고, 재시도할 때 같은 번호를 유지하세요. 같은 ID를 한 배치에 두 번 넣을 수 없습니다.

새 버전이 더 클 때만 문서 전체를 변경합니다. 성공 응답은 `{"applied":2,"ignored":1}` 형식입니다. 같은 ID에 같은 버전의 이벤트를 동시에 보내면 먼저 커밋된 내용이 유지됩니다. 삭제도 버전을 보관하므로 오래된 갱신 이벤트가 뒤늦게 도착해도 문서를 복원하지 않습니다. 삭제보다 높은 버전으로 다시 쓰면 복원됩니다.

문서 배치 응답의 `X-TextQ-Writer` 헤더는 서버 시작 시 무작위로 부여한 식별자입니다. 부하 테스트에서 서로 다른 서버가 쓰기를 처리했는지 확인할 수 있습니다.

```sh
curl -fsS -X DELETE "$URL/indexes/problems/documents/p1?version=2" \
  -H "Authorization: Bearer $TEXTQ_MASTER_KEY"
curl -fsS -X POST "$URL/indexes/problems/optimize" \
  -H "Authorization: Bearer $TEXTQ_MASTER_KEY"
```

삭제는 검색에서 제외하는 논리 삭제입니다. Lance의 이전 버전에는 원문이 남을 수 있습니다. 최적화는 오래된 버전을 제거하지 않으므로 저장소 보존 정책은 별도로 관리해야 합니다.

### 질의와 결과

```json
{
  "q": "그래프",
  "filter": {
    "and": [
      {"field": "tags", "op": "in", "value": ["graph", "tree"]},
      {"field": "difficulty", "op": "gte", "value": 2}
    ]
  },
  "sort": ["difficulty:desc", "number:asc"],
  "offset": 0,
  "limit": 20,
  "fuzzy": false
}
```

- 응답은 `{"hits":[...],"total":2,"offset":0,"limit":20,"fuzzy":false}` 형태입니다. `total`은 권한과 필터를 통과한 고유 문서 수입니다. `fuzzy`는 실제로 오타 보정 결과가 사용됐는지 표시합니다.
- 빈 `q`는 필터와 권한에 맞는 문서를 나열합니다. 검색어는 최대 1,024바이트, 16단어입니다. `limit`은 기본 20, 범위 1~100이고 `offset`은 최대 100,000입니다.
- 기본 순서는 번호 일치, 제목 전체 일치, 제목 부분 일치, 공백 제거·초성 일치, 본문 BM25 점수 순입니다. 동점이면 문자열로 변환한 기본 키를 오름차순으로 비교합니다. `sort`를 지정하면 요청한 정렬이 관련도보다 우선합니다.
- `트리`가 `테스트 리포트`에도 일치하는 일을 피하려고 공백 제거는 공백을 제외하고 한글 네 음절 이상일 때만 적용합니다. `A+B`, `C++` 등 기호가 포함된 본문 검색은 정규화한 문자열 그대로 찾습니다.
- 정확한 결과가 없고 `fuzzy`가 켜져 있으면 한글 또는 영문 단일 단어 4~32자에 한해 편집 거리 1까지 재검색합니다. 기본값은 `true`입니다.
- `filterableAttributes`에 등록한 필드만 필터링합니다. `eq`는 단일 값 일치 또는 배열 원소 포함, `in`은 하나 이상 포함, `all`은 모두 포함입니다. `gt`, `gte`, `lt`, `lte`는 단일 정수에 적용합니다. `and`와 `or`를 중첩할 수 있습니다. SQL 문자열은 받지 않습니다.
- 필터와 정렬에는 문자열(최대 1,024바이트), 부호 있는 64비트 정수, 불리언을 사용합니다. 필터는 배열도 지원합니다. `sortableAttributes`는 스칼라 필드만 지원하고 누락값은 마지막에 옵니다.
- `/multi-search`는 각 항목에 `index`를 추가합니다. 한 항목이라도 허용되지 않으면 전체 요청을 거절합니다. 결과 배열은 `results`에 담깁니다.

## 저장소와 운영

| 환경 변수 | 기본값 | 의미 |
| --- | --- | --- |
| `TEXTQ_MASTER_KEY` | 필수 | 쓰기·조회용 관리자 키 |
| `TEXTQ_SEARCH_KEYS` | `[]` | 읽기 전용 키와 허용 인덱스 목록을 담은 JSON 배열 |
| `TEXTQ_URI` | 로컬 `./data`, 이미지 `/data` | 디렉터리, `gs://bucket/prefix` 또는 `s3://bucket/prefix` |
| `LANCE_LANGUAGE_MODEL_HOME` | 이미지 `/opt/textq/models` | `lindera/ko-dic/config.yml`의 기준 디렉터리 |
| `PORT` | `8080` | 컨테이너 수신 포트 |
| `TEXTQ_PORT` | `8080` | Compose 호스트 포트 |
| `RUST_LOG` | `lancedb_textq=info` | 로그 필터 |

키는 서로 달라야 하며 공백이 없는 ASCII 문자 16~512개를 받습니다. 예를 들어 `[{"key":"<reader key>","indexes":["problems"],"subject":"author"}]`로 설정하면 이 키의 소유자는 샘플 초안도 검색할 수 있습니다. 실서비스에서는 키를 무작위로 생성하세요.

### 서버리스와 객체 저장소

1. 동일한 이미지를 Cloud Run에 배포할 경우 `TEXTQ_URI`에 서비스 전용 GCS 경로를 지정합니다. 비밀 값은 런타임에서 주입하고 서비스 계정에 필요한 저장소 권한만 부여합니다. 컨테이너의 기본 `/data`는 Cloud Run의 영구 볼륨이 아닙니다.
2. [Lance 객체 저장소 설정](https://lance.org/guide/object_store/)을 따릅니다. 저장소는 일관된 읽기와 목록 조회, 동일 경로에 대한 원자적 조건부 생성을 보장해야 합니다. Cloud Run에서는 버킷의 `gs://` 경로를 직접 사용하세요.
3. 여러 서버가 같은 인덱스에 쓰기와 최적화를 요청할 수 있습니다. 모든 서버가 동일한 저장소 경로와 권한 설정, 사전을 사용해야 합니다. 로컬 디스크를 공유하려면 모든 프로세스가 같은 파일 시스템을 봐야 합니다.
4. 최초 배치가 검색 인덱스를 생성합니다. 이후 변경분도 바로 조회하며 `optimize`가 미색인 데이터를 병합합니다. 대량 적재 후 또는 변경량에 맞춰 관리자가 실행하세요. 쓰기 중 일시적 실패가 있으면 같은 버전의 배치를 재시도할 수 있습니다.
5. 하나의 검색은 같은 테이블 버전에서 수행합니다. 서로 다른 페이지 요청 사이에는 데이터가 바뀔 수 있습니다. 정확한 총건수와 정렬을 위해 일치 행의 ID를 조회하고, 응답 페이지의 원문만 추가로 가져옵니다. 매우 넓은 질의와 객체 저장소 왕복 비용은 실제 데이터로 측정하세요.

S3 호환 저장소에서 검증한 환경 변수 조합은 다음과 같습니다. 엔드포인트와 리전을 실제 저장소에 맞추고, 자격 증명은 실행 환경에서 주입하세요.

```sh
export TEXTQ_URI=s3://my-bucket/textq
export AWS_ENDPOINT=https://s3.example.org
export AWS_REGION=us-east-1
```

### 여러 서버에서 쓰기

- 인덱스를 동시에 생성하면 첫 번째 커밋만 성공하고 나머지는 HTTP 409를 받습니다. 각 서버 안에서는 인덱스별로 쓰기를 직렬화합니다. 서버 간에는 Lance의 조건부 커밋과 기본 키 기반 충돌 감지를 사용해, 경합한 변경을 새 테이블 버전에서 다시 평가합니다.
- 일시적인 경합이 계속되거나 최초 색인을 만드는 중이면 HTTP 503과 `Retry-After`를 반환할 수 있습니다. 쓰기가 먼저 반영된 뒤 색인 생성이 실패할 수도 있습니다. 같은 문서와 버전으로 재시도하면 반영된 변경은 `ignored`로 집계됩니다.
- `gs://`와 `s3://`는 프로세스의 첫 쓰기 전에 전용 경로 아래 `.textq-write-check-<UUID>`를 조건부로 생성하고 같은 경로에 대한 두 번째 생성을 거부하는지 확인한 후 삭제합니다. 읽기 전용 요청에는 검사를 수행하지 않습니다. 생성·삭제 권한이 필요하며, 조건을 무시하는 저장소는 HTTP 501로 쓰기를 거절합니다. 이 검사는 저장소의 동시성 보장을 대체하지 않습니다.
- 기본 키 선언이 없는 이전 버전에서 업그레이드할 때는 기존 서버의 쓰기를 중단하고 새 버전으로 교체하세요. 첫 쓰기 또는 비어 있지 않은 인덱스의 `optimize`가 문서 ID만 읽어 중복을 확인한 후 기본 키를 등록합니다. 기존 ID 수에 비례해 일시적으로 메모리가 필요합니다. 중복이 있으면 HTTP 409를 반환하고 원본을 보존합니다. 원본 데이터로 새 인덱스를 만들어 복구하세요.
- [Lance의 기본 키](https://github.com/lancedb/lancedb/blob/b21c885fcced6deeaa8b13111d09eb06742c1361/rust/lancedb/src/table/primary_key.rs)는 그 자체로 중복을 차단하지 않습니다. 같은 테이블은 이 버전의 TextQ API를 통해서만 수정하세요.

로컬 검증에는 파일 시스템, GCS XML API 에뮬레이터와 S3 호환 RustFS를 사용합니다. 실제 트래픽을 옮기기 전에 [Cloud Run과 GCS 측정 가이드](docs/benchmark.md)에 따라 쓰기가 여러 인스턴스에 분산되는지, 검색 지연과 사용량이 어느 정도인지 확인하세요.

## 로컬 개발

Rust 1.99.0, C/C++ 빌드 도구, CMake, `protoc`, pkg-config, OpenSSL 개발 패키지를 준비하세요. 사전 설치 스크립트는 Python 3 표준 라이브러리를 사용합니다.

```sh
export LANCE_LANGUAGE_MODEL_HOME="$PWD/.models"
./scripts/install-ko-dic.sh
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
cargo run --locked
```

로컬 디스크만 사용할 경우 `cargo run --locked --no-default-features`로 클라우드 의존성을 줄일 수 있습니다. `simple` 토크나이저와 한글 부분 문자열·초성 검색에는 사전이 필요 없습니다.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked --test http korean_morphology -- --ignored
cargo test --locked --test http large_index_smoke -- --ignored --nocapture
python3 -B -m unittest discover -s tests -p 'test_*.py'
```

한국어 형태소 분석은 [Lindera 3.0.7](https://github.com/lindera/lindera/releases/tag/v3.0.7)과 [mecab-ko-dic](https://github.com/lindera/mecab-ko-dic) 사전을 사용합니다. 설치 스크립트는 SHA-256을 검증하고 사전 디렉터리에 출처와 라이선스 고지를 함께 저장합니다.
