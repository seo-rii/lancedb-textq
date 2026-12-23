# lancedb-textq

[English](README.md) · **한국어** · [HTTP API](docs/api.ko.md) · [OpenAPI](docs/openapi.yaml) · [운영](docs/operations.ko.md) · [벤치마크](docs/benchmark.ko.md) · [MIT](LICENSE)

TextQ는 JSON 문서를 검색하는 셀프 호스팅 HTTP 서버입니다. 제목은 부분 문자열로 찾고 긴 본문은 BM25로 정렬합니다. 한국어 초성 검색과 띄어쓰기 차이도 지원합니다. Rust 프로세스 안에서 [LanceDB](https://github.com/lancedb/lancedb)를 실행하므로 임베딩 모델이나 별도의 데이터베이스 서버를 준비할 필요가 없습니다.

예를 들어 **ㄱㄹㅍ**만 입력해도 **그래프 탐색**을 찾을 수 있습니다. 같은 요청에서 태그로 결과를 좁히고 난이도순으로 정렬할 수 있습니다. 읽기 권한이 없는 비공개 초안은 검색 결과와 전체 건수에서 모두 제외됩니다.

| 하고 싶은 일 | TextQ의 동작 |
| --- | --- |
| 일상적인 문장으로 찾기 | [자연어·하이브리드 검색](docs/natural-search.ko.md)을 선택하면 인덱스별 유의어와 필터 규칙을 적용합니다. 직접 만든 벡터나 자체 임베딩 서버를 사용해 키워드 검색과 코사인 유사도 검색의 순위를 합칠 수도 있습니다. |
| 복합 검색과 집계 | [검색식](docs/api.ko.md#복합-검색)에서 필드별 검색어와 필터를 `and`, `or`, `not`으로 조합하고, 검색 결과 전체에서 브랜드별 상품 수 등을 집계합니다. |
| 이름 일부, 기호, 번호로 찾기 | 부분 문자열 검색은 `C++`와 `A+B` 같은 기호를 보존합니다. 번호 필드를 지정하면 입력한 숫자와 정확히 일치하는 문서를 먼저 보여 줍니다. |
| 제목과 본문을 함께 검색하기 | 기본 순서는 제목 전체 일치, 제목 부분 일치, 본문 일치 순입니다. 본문에는 `simple` 토크나이저나 이미지에 포함된 한국어 `ko-dic` 사전을 사용합니다. |
| 검색 결과의 공개 범위 제한하기 | 읽기 전용 키마다 허용 인덱스를 지정합니다. 선택적으로 접근 규칙을 설정해 공개 문서와 본인 소유 문서만 보여 줄 수 있습니다. |
| 문서 동기화하기 | 신뢰하는 동기화 프로세스에 필요한 인덱스만 허용한 [쓰기 키](docs/operations.ko.md#키와-문서-공개-범위)를 발급하세요. 요청 한 번에 최대 1,000건을 갱신하거나 [일괄 삭제](docs/api.ko.md#문서-일괄-삭제)할 수 있습니다. |
| 변경 이벤트 다시 보내기 | 문서별로 증가하는 버전 번호를 사용합니다. 재시도하거나 순서가 뒤바뀐 이벤트가 도착해도 더 최근의 수정이나 삭제가 유지됩니다. |
| 서버 여러 대로 운영하기 | 같은 파일 시스템을 공유하거나 원자적 조건부 생성을 지원하는 GCS 또는 S3 호환 저장소에 여러 프로세스가 직접 쓸 수 있습니다. |
| 반복 검색 속도 높이기 | 기본적으로 각 프로세스가 검색 결과를 메모리에 저장합니다. [`TEXTQ_REDIS_URL`](docs/operations.ko.md#검색-결과-캐시)을 설정하면 Redis나 Valkey로 서버 간에 결과를 공유합니다. 검색할 때마다 최신 테이블 버전과 읽기 권한을 먼저 확인합니다. |
| 운영하고 모니터링하기 | [인덱스 목록과 통계를 조회하고 삭제](docs/api.ko.md#인덱스-목록-통계-삭제)합니다. 준비 상태를 확인하고 [Prometheus 지표](docs/operations.ko.md#지표와-로그)를 수집하며, [이전 버전을 제거](docs/operations.ko.md#이전-버전-제거)해 저장 공간을 확보합니다. |
| 저장 데이터 암호화하기 | Redis에 저장하는 검색 결과는 항상 암호화합니다. 문서와 검색 인덱스를 비롯한 LanceDB 객체 내용도 암호화하려면 새 빈 저장소에 데이터를 적재하기 전에 [저장소 암호화](docs/operations.ko.md#저장-데이터-암호화)를 설정하세요. |

## 빠르게 시작하기

Docker와 Compose v2, Git, OpenSSL, 최신 `curl`을 준비하세요. 새 Compose 프로젝트에서 아래 명령을 같은 POSIX 셸에 차례로 입력합니다. 최초 빌드에서는 Rust로 LanceDB와 TextQ를 컴파일하고 체크섬을 확인한 한국어 사전을 설치하므로 충분한 시간과 디스크 공간이 필요합니다.

```sh
git clone https://github.com/seo-rii/lancedb-textq.git
cd lancedb-textq
```

### 1. 서버 실행하기

관리자 키와 검색 키를 따로 만듭니다. 이 예제의 검색 키로는 아래에서 만들 세 인덱스를 조회할 수 있습니다. 관리자 키는 애플리케이션의 서버 측에서만 사용하세요.

```sh
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export READER_KEY="$(openssl rand -hex 32)"
export TEXTQ_SEARCH_KEYS="$(printf '[{"key":"%s","indexes":["problems","articles","catalog"]}]' "$READER_KEY")"
export TEXTQ_PORT=8080
export URL="http://127.0.0.1:$TEXTQ_PORT"

docker compose up --build -d
curl -fsS -w '\n' --retry 10 --retry-delay 1 --retry-connrefused "$URL/health"
```

상태 확인 요청이 성공하면 `{"status":"ok"}`가 반환됩니다. Compose는 호스트의 루프백 주소로만 포트를 엽니다. 8080 포트를 이미 쓰고 있다면 `URL`을 설정하고 Compose를 실행하기 전에 `TEXTQ_PORT`를 변경하세요. Rust로 직접 실행하려면 [바이너리 실행과 한국어 사전](docs/operations.ko.md#바이너리-실행과-한국어-사전)을 참고하세요.

### 2. 인덱스 만들고 문서 세 건 넣기

[인덱스 정의](examples/index.json)에서 제목과 본문 검색, 태그, 정렬, 공개 범위를 지정합니다. [예제 문서](examples/documents.json)는 공개 문제 두 건과 비공개 초안 한 건입니다.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes" --data-binary @examples/index.json

printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/problems/documents" --data-binary @examples/documents.json
```

각각 `{"name":"problems"}`와 `{"applied":3,"ignored":0}`가 반환됩니다. 같은 인덱스를 다시 만들면 HTTP 409가 발생합니다. 같은 문서 배치를 그대로 다시 보내면 `{"applied":0,"ignored":3}`이 반환됩니다.

### 3. 읽기 전용 키로 검색하기

```sh
printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/problems/search" -d '{"q":"ㄱㄹㅍ","limit":10}'
```

```json
{
  "hits": [
    {
      "id": "p1", "_version": 1, "number": 101, "title": "그래프 탐색",
      "content": "그래프를 너비 우선 탐색으로 순회한다.",
      "tags": ["graph", "bfs"], "difficulty": 2, "visible": true
    }
  ],
  "total": 1, "offset": 0, "limit": 10, "fuzzy": false
}
```

비공개 초안의 제목에도 검색어가 일치하지만, 이 키에는 초안을 읽을 권한이 없습니다. 같은 요청에서 `q`를 바꿔 보세요.

| 검색어 | 공개 문서 결과 | 일치하는 이유 |
| --- | --- | --- |
| `그래프` | `p1`, `p2` | 제목에 있는 문서 다음으로 본문에서 조사가 붙은 단어를 찾습니다. |
| `최단경로` | `p2` | 제목 `최단 경로`의 띄어쓰기 차이를 허용합니다. |
| `102` | `p2` | 문서의 번호가 일치합니다. |
| `""` (빈 문자열) | `p1`, `p2` | 이 키로 읽을 수 있는 모든 문서를 나열합니다. |

### 4. 영어 본문 검색하기

이 예제는 1단계만 마치면 독립적으로 실행할 수 있습니다. `articles` 인덱스는 기본 `simple` 토크나이저를 사용합니다. 정의에 `access`가 없으므로 이 인덱스를 조회할 수 있는 키는 모든 문서를 볼 수 있습니다.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' "$URL/indexes" \
    -d '{"name":"articles","searchableAttributes":[
      {"field":"title","type":"substring"},
      {"field":"body","type":"fulltext","tokenizer":"simple"}
    ]}'

printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/articles/documents" -d '{"documents":[
      {"id":"a","_version":1,"title":"Routing","body":"Find the shortest route on a map."},
      {"id":"b","_version":1,"title":"Transit","body":"Display every bus route."}
    ]}'

printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/articles/search" -d '{"q":"shortest route"}'
```

두 단어가 모두 들어 있는 `a`만 검색됩니다. `route`로 검색하면 두 문서가 모두 나오고, `outi`를 입력하면 제목 `Routing`의 일부와 일치합니다.

### 5. 상품 검색과 집계하기

1단계에서 설정한 키로 [상품 인덱스](examples/catalog.json)를 만들고 [상품 네 개](examples/catalog-documents.json)를 넣습니다. [검색 요청](examples/catalog-search.json)은 이름이 `travel`로 시작하거나 설명에 `weather proof`가 포함된 상품을 찾습니다. 리퍼 제품을 제외하고 재고가 있는 50~100 가격대의 상품만 남깁니다.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes" --data-binary @examples/catalog.json

printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/catalog/documents" --data-binary @examples/catalog-documents.json

printf 'Authorization: Bearer %s\n' "$READER_KEY" |
  curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' \
    "$URL/indexes/catalog/search" --data-binary @examples/catalog-search.json
```

검색에 맞는 상품은 두 개입니다. 가격순으로 한 건만 요청했으므로 첫 페이지에는 `Daypack`만 보입니다. `facets.tags`에서 `bags`의 개수는 두 상품을 모두 세어 2입니다. 다음 상품인 `Travel bag`을 보려면 요청에 `"offset": 1`을 추가하세요.

### 6. 서버 종료하기

```sh
docker compose down
```

이름이 지정된 볼륨은 유지됩니다. 같은 Compose 프로젝트 이름과 키로 다시 실행하면 기존 인덱스를 조회할 수 있습니다. 저장 위치를 변경하기 전에 [복구와 인덱스 재구축](docs/operations.ko.md#복구와-인덱스-재구축)을 확인하세요.

## 애플리케이션에 연결하기

원본 문서는 애플리케이션 데이터베이스에서 관리하세요. 변경할 때마다 고정 ID와 문서별로 증가하는 양의 정수 `_version`을 포함해 문서 전체를 전송합니다. 삭제할 때도 더 큰 버전을 사용합니다. 전송에 실패하면 원래 버전으로 재시도하세요. 쓰기가 성공하면 바로 검색할 수 있습니다. 변경분이 쌓이면 TextQ가 [백그라운드에서 색인을 갱신합니다](docs/operations.ko.md#인덱스-최적화). 대량 적재 후에는 `optimize`를 직접 실행하세요.

- **데이터 구조** — 인덱스마다 정의, 원본 문서, 검색 데이터를 하나의 Lance 테이블에 저장합니다. 정의는 생성 시 고정됩니다. 변경하려면 새 인덱스를 만들고 데이터를 다시 적재한 뒤 클라이언트를 전환합니다.
- **접근 권한** — 기본적으로 문서 전체를 반환합니다. [`attributesToRetrieve`](docs/api.ko.md#검색)로 응답 크기를 줄일 수 있습니다. 문서 열람 권한이 있으면 모든 필드를 요청할 수 있으므로 민감한 필드는 적재 전에 제거하세요. 사용자별 키는 신뢰하는 백엔드에서 관리하고 원격 통신에는 TLS를 사용하세요.
- **규모와 비용** — 검색 한 번은 동일한 테이블 스냅샷을 사용합니다. 정확한 건수를 계산하려면 일치한 행의 ID를 확인해야 합니다. 범위가 넓은 질의와 객체 저장소 통신량을 실제 데이터로 측정하세요. [벤치마크 가이드](docs/benchmark.ko.md)에 문서 32,000건 측정 예제와 서버 4개를 사용하는 테스트가 있습니다.
- **업그레이드** — 모든 서버를 업그레이드한 뒤에 새 인덱스를 만들고, 기존 인덱스에는 `optimize`를 한 번 실행하세요. 자세한 순서는 [업그레이드 절차](docs/operations.ko.md#이전-버전에서-업그레이드하기)를 확인하세요. 문서 기본 키 정보가 없는 오래된 테이블에는 [별도의 마이그레이션 절차](docs/operations.ko.md#이전-버전의-테이블-업그레이드)를 먼저 적용합니다.

## 문서

| 가이드 | 내용 |
| --- | --- |
| [HTTP API](docs/api.ko.md) · [OpenAPI 3.1](docs/openapi.yaml) | 인덱스 생성과 관리, 버전별 쓰기, 필터, 정렬, 페이지 처리, 다중 검색, 오류 대응 |
| [운영](docs/operations.ko.md) | 키 구성, 바이너리 실행, 저장소 선택, 다중 인스턴스 운영, 모니터링, 데이터 복구 |
| [벤치마크](docs/benchmark.ko.md) | 로컬 성능 측정, 동시 쓰기 검증, 저장소와 Cloud Run 비용 추정 |
| [기여 방법](CONTRIBUTING.ko.md) | Rust 환경 준비, 소스 구조, 테스트, 변경 제안 |
| [보안](SECURITY.ko.md) | 관리자에게 보안 문제를 비공개로 제보하는 방법 |

버그와 기능 제안은 [GitHub Issues](https://github.com/seo-rii/lancedb-textq/issues)에 남겨 주세요. 영어와 한국어로 기여할 수 있습니다.

## 라이선스와 사용한 프로젝트

TextQ 소스 코드와 문서는 [MIT 라이선스](LICENSE)로 배포합니다. 의존성과 사전 데이터에는 각 프로젝트의 라이선스가 적용됩니다.

TextQ는 [LanceDB](https://github.com/lancedb/lancedb), [Lance](https://github.com/lance-format/lance), [Apache Arrow](https://github.com/apache/arrow-rs), [Axum](https://github.com/tokio-rs/axum)을 사용합니다. [사전 설치 스크립트](scripts/install-ko-dic.sh)는 [mecab-ko-dic](https://github.com/lindera/mecab-ko-dic)으로 만든 [Lindera 3.0.7](https://github.com/lindera/lindera/releases/tag/v3.0.7) 데이터를 내려받습니다. 이미지 안의 TextQ 라이선스는 `/usr/local/share/doc/lancedb-textq/LICENSE`에, 사전의 `COPYING`, `LICENSE-LINDERA`, `NOTICE`는 `/opt/textq/models/lindera/ko-dic/`에 있습니다.
