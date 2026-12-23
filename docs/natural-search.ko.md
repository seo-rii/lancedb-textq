# 자연어·하이브리드 검색

[홈](../README.ko.md) · [English](natural-search.md) · **한국어** · [HTTP API](api.ko.md) · [운영](operations.ko.md)

검색어 `q`와 함께 `natural: {}`를 보내면 여러 필드에 걸쳐 검색어의 개념을 찾습니다. 서버에 인덱스별 프로필을 등록하면 주요 구절을 인식하고 불필요한 단어를 빼거나 검색 의도를 필터로 변환할 수 있습니다. `natural.hybrid`를 추가하면 같은 단어가 없는 문서도 의미가 비슷한 순서로 찾을 수 있습니다.

| 목적 | 설정 | 적용 방법 |
| --- | --- | --- |
| 인덱스별 검색어 처리 | `TEXTQ_SEARCH_PROFILES`에 로컬 JSON 파일 경로 지정 | 파일을 읽도록 재시작합니다. 기존 인덱스를 그대로 사용합니다. |
| 직접 만든 임베딩 사용 | 인덱스의 `vector`, 문서의 `_vector`, 검색 요청의 `natural.hybrid.vector` | 새 인덱스를 만들고 벡터를 적재합니다. 임베딩 서버는 없어도 됩니다. |
| 자동 임베딩 | 벡터 인덱스, 프로필의 `embedding`, `TEXTQ_EMBEDDING_URL` | 호환되는 임베딩 서버를 실행하고 원문을 적재합니다. |

기본 `q`와 복합 검색 `query`는 기존 방식대로 동작합니다. 기본 상태에서는 임베딩 서버가 설정되어 있지 않아 텍스트를 모델로 전송하지 않습니다. 다음 예제는 가상의 문서와 직접 지정한 작은 벡터를 사용합니다.

## 로컬 예제 실행

저장소 최상위에 다음 내용을 `compose.guides.yaml`로 저장하세요. 서버는 시작할 때 프로필을 읽습니다. UID 10001이 파일을 읽을 수 있어야 합니다.

```yaml
services:
  textq:
    environment:
      TEXTQ_SEARCH_PROFILES: /etc/textq/profiles.json
    volumes:
      - ./examples/natural-profiles.json:/etc/textq/profiles.json:ro
```

새 Compose 프로젝트 이름과 사용하지 않는 로컬 포트를 선택하고 같은 POSIX 셸에서 명령을 실행하세요. 바이너리를 직접 실행한다면 [프로필](../examples/natural-profiles.json)의 절대 경로와 새 `TEXTQ_URI`를 지정합니다.

```sh
export TEXTQ_PORT=18080
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export READER_KEY="$(openssl rand -hex 32)"
export TEXTQ_SEARCH_KEYS="$(printf '[{"key":"%s","indexes":["guides"]}]' "$READER_KEY")"
export URL="http://127.0.0.1:$TEXTQ_PORT"
docker compose -p textq-guides -f compose.yaml -f compose.guides.yaml up --build -d
curl -fsS --retry 10 --retry-connrefused "$URL/health"

textq_post() {
  printf 'Authorization: Bearer %s\n' "$1" |
    curl -fsS -w '\n' -H @- -H 'Content-Type: application/json' "$URL$2" --data-binary "$3"
}
textq_post "$TEXTQ_MASTER_KEY" /indexes @examples/guides.json
textq_post "$TEXTQ_MASTER_KEY" /indexes/guides/documents @examples/guide-documents.json
textq_post "$READER_KEY" /indexes/guides/search @examples/guide-search.json
```

[인덱스](../examples/guides.json)는 문서마다 2차원 벡터를 저장합니다. [문서 6건](../examples/guide-documents.json)을 적재한 뒤 [검색 요청](../examples/guide-search.json)으로 저렴한 등산 안내서를 찾습니다.

```json
{
  "q": "please show me affordable hiking",
  "natural": {"hybrid": {"vector": [1, 0], "k": 2, "minScore": 0.5}},
  "attributesToRetrieve": ["id", "title"]
}
```

| 순위 | 문서 | 검색된 이유 |
| --- | --- | --- |
| 1 | `b` Trekking gear | 유의어와 벡터 검색에 모두 일치합니다. |
| 2 | `a` Hiking by lakes | 사용자가 입력한 단어가 일치합니다. |
| 3 | `c` Forest paths | 벡터가 가장 가깝습니다. 키워드 검색 1위와 합산 점수가 같아 ID 순으로 배치됩니다. |
| 4 | `d` Walking in the hills | 단방향 관련어가 일치합니다. |

가격 필터에서 `e`가 제외되고 읽기 권한이 없는 비공개 초안 `f`도 제외됩니다. 두 문서는 벡터 후보 수를 차지하지 않습니다. 응답은 `total: 4`, `semantic: "used"`입니다. 같은 프로필로 다음 키워드 검색을 실행하면 `a`와 `b`가 나옵니다.

```sh
textq_post "$READER_KEY" /indexes/guides/search '{"q":"저렴한 등산 코스를 찾아줘","natural":{}}'
docker compose -p textq-guides -f compose.yaml -f compose.guides.yaml down
```

이름 있는 볼륨은 유지됩니다. 처음부터 다시 실행하려면 다른 프로젝트 이름을 사용하세요.

## 어휘 설정

파일은 인덱스 이름별로 프로필을 담은 최대 4 MiB의 JSON 객체입니다. [예제 파일](../examples/natural-profiles.json)을 참고하세요. 각 프로필에 `rules`와 `embedding` 중 필요한 항목을 넣습니다. 규칙이 없으면 공백으로 구분한 서로 다른 단어를 각각 한 개념으로 처리합니다.

| `rules` 항목 | 예제 | 동작 |
| --- | --- | --- |
| `synonyms` | `[["hiking","trekking","등산"]]` | 같은 그룹의 다른 표현까지 찾습니다. 그룹당 2~8개를 넣고 그룹끼리 겹치지 않게 구성합니다. |
| `related` | `[{"from":"hiking","to":["walking"]}]` | 원래 검색어에 `from`이 있을 때만 순위가 낮은 관련 표현 1~8개를 추가합니다. |
| `keywords` | `["national park","C++"]` | 지정한 구절을 한 개념으로 처리합니다. 유의어와 관련어도 지정할 수 있습니다. |
| `stopWords` | `["please show me","찾아줘"]` | 일치하는 구절을 키워드 평가에서 제외합니다. |
| `filters` | `[{"phrase":"affordable","filter":{"field":"price","op":"lte","value":30}}]` | 두 검색 경로에 같은 [구조화된 필터](api.ko.md#필터와-정렬)를 적용합니다. 인덱스에 등록된 필터 필드가 필요합니다. 등록되지 않았다면 이 구절이 든 검색에 HTTP 503과 `server_misconfigured` 코드를 반환합니다. |

소문자 변환과 NFC·공백 정규화 후 단어별로 가장 긴 등록 구절을 먼저 찾습니다. 정확히 일치하는 항목을 우선합니다. 단어를 감싼 따옴표, 괄호, 문장 부호와 등록된 표현에 붙은 일부 한국어 조사를 무시하므로 `등산을`로 `등산` 규칙을 사용할 수 있습니다. 규칙에는 전각이 아닌 일반 문자와 숫자를 사용하세요. 미등록 용어는 인덱스의 기존 검색 방식을 따릅니다. 전문 검색 필드의 `ko-dic`은 문서와 질의의 한국어 형태소를 분석합니다. 이런 필드 하나가 전체 검색어에 한꺼번에 일치하면 모든 개념이 일치한 것으로 계산합니다. `keywords`는 검색 시점의 규칙으로 설치된 사전을 수정하지 않습니다. 여러 단어로 된 표현은 한 필드에서 기존 검색 방식으로 일치 여부를 판단합니다. 연속된 문자열이 필요할 때는 복합 검색의 `phrase`를 사용하세요.

같은 개념의 유의어를 둘 다 입력해도 한 개념으로 계산하고 두 표현 모두 원문으로 간주합니다. 검색어는 한 단계만 확장됩니다. 확장된 단어로 다른 규칙이나 필터를 실행하지 않습니다. 서로 다른 필터 구절과 직접 전달한 필터는 모두 AND로 결합합니다. 필터만 남으면 조건에 맞는 문서를 나열합니다. 빈 검색어나 불용어만 남는 질의에는 HTTP 400을 반환합니다. 인덱스별 프로필에는 관련어 대상까지 합쳐 구절을 4,096개까지 넣을 수 있습니다. 구절당 최대 256바이트, 16단어입니다. 검색어는 1,024바이트, 16단어, 확장 후 총 32개 표현까지 허용합니다.

기본적으로 모든 개념을 찾아야 합니다. `{"q":"hiking lake forest","natural":{"minimumMatch":2}}`처럼 최소 일치 개수를 1부터 전체 개념 수 사이에서 조정할 수 있습니다. 이 값은 키워드 검색에만 적용됩니다. 벡터 검색에도 반드시 적용할 조건은 필터로 지정하세요.

## 벡터 준비

인덱스 생성 시 `"vector":{"model":"my-model-v1","dimensions":384,"fields":["title","summary"]}`를 지정합니다. 모델 버전을 구분할 고정 ID와 1~4,096 사이의 차원을 사용하세요. 서로 다른 검색 필드 1~8개를 임베딩 입력 순서대로 나열합니다. 각 벡터는 해당 필드 전체를 표현하므로 하이브리드 검색에서 검색 대상을 제한할 때는 모든 벡터 원본 필드를 포함해야 합니다.

**클라이언트에서 벡터 전달** · 문서 전체를 교체할 때마다 `_vector`에 설정한 차원과 일치하는 유한 숫자 배열을 보냅니다. 영벡터는 사용할 수 없습니다. 검색 시 같은 모델로 만든 벡터를 `natural.hybrid.vector`에 넣습니다. TextQ는 벡터를 정규화하고 같은 버전의 Lance 행에 float32로 저장합니다. 필드 선택에 `_vector`를 지정해도 내부 벡터를 반환하지 않습니다. 인덱스에 `vector`가 없으면 `_vector`는 일반 JSON 필드입니다. 직접 전달하거나 자동 생성한 벡터가 없어도 키워드 검색은 가능합니다. 문서를 교체하면 같은 입력으로 만든 자동 임베딩을 재사용할 수 있는 경우를 제외하고 기존 벡터는 사라집니다.

**서버에서 벡터 생성** · 다음 설정을 프로필에서 `rules`와 같은 위치에 넣습니다. 실제 모델에 맞춰 ID, 차원과 접두어를 설정하세요.

```json
{
  "embedding": {
    "model": "my-model-v1",
    "queryPrefix": "query: ",
    "documentPrefix": "passage: ",
    "maxInputBytes": 2048,
    "sendDimensions": false
  }
}
```

프로필의 `model`은 인덱스 `vector` 설정의 모델과 같아야 합니다. 일치하지 않는 새 인덱스는 만들 수 없습니다. 이미 있는 인덱스와 프로필이 맞지 않으면 임베딩이 필요한 쓰기와 하이브리드 검색에 HTTP 503과 `server_misconfigured` 코드를 반환하고 서버 로그에 인덱스 이름을 기록합니다.

`TEXTQ_EMBEDDING_URL`에는 임베딩 요청을 처리하는 전체 URL을 지정합니다. 같은 호스트 또는 네트워크 네임스페이스의 예는 `http://127.0.0.1:8081/v1/embeddings`입니다. 원격 서버에는 HTTPS가 필요합니다. URL에 자격 증명, 쿼리 문자열, 프래그먼트를 넣지 마세요. 리디렉션과 환경 프록시는 사용하지 않습니다. 선택적으로 `TEXTQ_EMBEDDING_KEY`에 Bearer 토큰을 설정합니다. 자동 임베딩을 켠 프로필이 하나 이상일 때만 엔드포인트를 지정합니다. 활성화한 모든 인덱스가 운영자가 정한 같은 서버를 사용합니다. Rust에서는 `SearchProfiles::from_json`의 결과를 [`AppBuilder::profiles`](operations.ko.md#rust-애플리케이션에-포함하기)에 전달하세요.

TextQ는 `{"model":"my-model-v1","input":["query: forest"]}`를 POST로 전송합니다. 벡터 차원을 줄일 수 있는 모델이라면 `sendDimensions`를 `true`로 설정해 `"dimensions"`를 함께 보낼 수 있습니다. 이 매개변수를 거부하는 서버가 많아 기본값은 `false`입니다. 응답 객체의 `data` 배열에 입력마다 `{"index":0,"embedding":[...]}` 형태의 항목이 있어야 합니다. 인덱스는 0부터 시작합니다. 호출당 최대 16개 입력과 최대 4 MiB의 응답을 처리합니다. `TEXTQ_EMBEDDING_TIMEOUT_MS` 기본값은 2,000밀리초입니다. 인덱스가 누락되거나 중복되거나 범위를 벗어난 응답, 잘못된 벡터는 거부합니다.

- **전송할 데이터** · 비공개 문서를 포함해 지정한 필드를 정규화하고 차례대로 줄바꿈으로 잇습니다. 문서 본문은 `maxInputBytes`(1~16,384, 기본 2,048)에 맞춰 UTF-8 문자 경계에서 자른 뒤 접두어를 붙입니다. 빈 입력은 건너뜁니다. 검색어는 필터 구절을 포함한 원래 질의를 정규화해 사용합니다. 두 접두어는 각각 최대 256바이트이며 기본값은 빈 문자열입니다. 이 정보를 처리할 수 있는 신뢰할 만한 서버만 설정하세요. 저장소 암호화는 활성화 시 Lance 객체에 적용됩니다. 별도 프로필 파일과 임베딩 서버의 데이터는 운영자가 관리합니다.
- **저장** · 직접 입력한 벡터가 우선합니다. 자동 임베딩은 이전 버전을 건너뛰고 같은 일괄 요청의 중복 입력과 버전 간 변경되지 않은 입력에 대해 생성한 벡터를 재사용합니다. 삭제는 임베딩 서버를 호출하지 않습니다. 문서 일괄 저장은 요청을 최대 4개씩 동시에 보냅니다. 시간 초과, 연결 실패, HTTP 408, 429, 500, 502, 503, 504에는 요청을 두 번까지 다시 보내며, 응답에 `Retry-After`가 있으면 최대 5초까지 기다립니다. 그래도 실패하면 일괄 저장 전에 HTTP 503과 `embedding_unavailable` 코드를 반환합니다. 같은 문서 버전으로 재시도하세요. 서버마다 완성된 벡터를 인덱스당 최대 32 MiB까지 10분 동안 메모리에 보관하므로 재시도할 때는 빠진 입력만 처리합니다. 검색할 때는 요청을 한 번만 보내고 실패하면 키워드 결과를 반환합니다. 서버 로그에는 엔드포인트, 키, 텍스트를 제외한 실패 원인을 기록합니다.
- **캐시** · 검색어 벡터에는 기존 메모리 캐시와 암호화된 Redis 캐시를 사용합니다. 데이터셋, 모델, 인코더 설정과 입력에 따라 항목을 구분합니다. 검색 페이지는 스냅샷, 접근 권한, 필터, 프로필과 요청 조건도 구분합니다. 프로필을 바꿔 재시작하면 기존 설정의 페이지를 재사용하지 않습니다. 복제본에 동일한 설정을 쓰세요. 모델 공간이나 원본 필드를 바꿀 때는 새 인덱스에 다시 적재합니다.

## 후보 선택과 순위

개별 검색과 `/multi-search`의 각 항목에서 `natural`을 사용할 수 있습니다. 비어 있지 않은 `q`가 필요합니다. `query`는 생략하고 `fuzzy`는 생략하거나 `false`로 지정합니다. 검색할 개념이 하나 이상 남을 때만 `natural.hybrid`를 사용합니다.

| `hybrid` 항목 | 동작 |
| --- | --- |
| `vector` | 검색어 벡터를 직접 보냅니다. 생략하면 설정한 임베딩 서버를 사용합니다. |
| `when` | `always`는 권한과 필터를 통과한 벡터가 하나 이상 있으면 벡터 검색을 실행하고 `noHits`는 키워드 결과가 없을 때만 실행합니다. `auto`는 키워드 결과가 없거나 입력이 세 단어 이상일 때 시도합니다. 숫자로만 된 검색어, 초성, 기호가 있는 한 단어, 정확히 일치하는 번호나 제목은 건너뜁니다. 직접 벡터를 보내면 기본값은 `always`, 그 외에는 `auto`입니다. |
| `k` | 조건을 만족하는 이웃을 1~1,000건까지 가져옵니다. 기본값은 50입니다. |
| `minScore` | 코사인 유사도 하한입니다. 경계값을 포함합니다. −1~1 중에서 정하며 기본값은 0.5입니다. 대표 질의로 모델에 맞는 값을 찾으세요. |

1. 두 검색 경로 모두 같은 스냅샷에서 문서 접근 권한, 삭제 여부, 명시한 필터와 구절에서 추출한 필터를 먼저 적용합니다. 개념당 가장 강한 일치 한 번만 평가합니다. 일치한 개념 수, 원문 일치 수, 유의어 일치 수, 필드 일치 수준, BM25 순으로 평가합니다.
2. LanceDB에서 조건을 통과한 벡터의 코사인 유사도를 정확히 계산합니다. 벡터 열을 읽으므로 문서 수가 늘면 비용도 증가합니다. `minimumMatch` 적용 전의 키워드 후보나 벡터 이웃을 합친 결과에서 중복을 제외한 문서 수가 100만 건을 넘으면 HTTP 400을 반환합니다. 넓은 범위를 검색할 때는 최상위 필터로 좁히세요.
3. 두 목록의 합집합을 구한 뒤 각 목록에서 문서가 얻은 `1 / (60 + 순위)`를 합칩니다. 동점 문서는 같은 순위를 받습니다. 명시적인 정렬이 가장 먼저 적용되고, 번호 일치, 부분 문자열 검색 필드 전체 일치, 합산 점수와 문서 ID 순으로 정렬합니다. 페이지를 나누기 전 고유한 문서 집합이 집계와 `total`의 기준입니다. 벡터 후보는 페이지 크기와 관계없이 최대 `k`건입니다.
4. 하이브리드 응답에는 `semantic`이 있습니다. 벡터 검색이 완료되면 이웃이 없어도 `used`, 조건에 맞는 공개 범위의 벡터가 없거나 실행을 건너뛰면 `skipped`입니다. 임베딩 요청이 실패하면 `unavailable`과 함께 캐시하지 않은 키워드 결과를 반환합니다. 잘못된 설정이나 벡터, 데이터베이스 오류는 오류로 반환합니다.
