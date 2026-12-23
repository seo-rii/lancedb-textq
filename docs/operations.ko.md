# TextQ 운영 가이드

[홈](../README.ko.md) · [English](operations.md) · **한국어**

TextQ는 인덱스마다 Lance 테이블 하나에 인덱스 정의, 문서, 버전과 검색용 데이터를 함께 보관합니다. 데이터를 적재하기 전에 영구 저장소를 정하세요. 장애가 발생했을 때 다시 구축할 수 있도록 원본 문서와 변경 이력도 보관합니다.

| 실행 환경 | 저장소 선택 | 확인할 사항 |
| --- | --- | --- |
| Docker 호스트 한 대 | [compose.yaml](../compose.yaml)에 정의된 이름 있는 볼륨 | 같은 Compose 프로젝트 이름을 유지하고 볼륨을 백업합니다. |
| 호스트 한 대에서 여러 프로세스 실행 | 같은 디렉터리의 절대 경로 | 모든 프로세스가 같은 파일을 볼 수 있고 파일 시스템이 원자적 커밋을 지원해야 합니다. |
| 여러 호스트에서 서버 실행 | `gs://` 또는 `s3://` URI로 직접 연결 | 조건부 쓰기, 읽기와 목록 조회의 일관성, 자격 증명과 지연 시간을 확인합니다. |

## 환경 설정

TextQ는 시작할 때 환경 설정을 읽습니다. 설정을 바꾸면 새 환경 변수로 바이너리를 재시작하거나 컨테이너를 다시 생성하세요. 빈 값은 설정하지 않은 것으로 처리합니다. 단, 암호화 키에 빈 값을 넣으면 오류가 발생합니다.

| 변수 | 기본값 | 용도 |
| --- | --- | --- |
| `TEXTQ_MASTER_KEY` | 필수 | 모든 인덱스에서 모든 작업을 할 수 있는 관리자 키 한 개 |
| `TEXTQ_SEARCH_KEYS` | `[]` | 읽기 전용 키, 허용한 인덱스 목록과 선택 항목인 사용자 ID를 담은 JSON 배열 |
| `TEXTQ_WRITE_KEYS` | `[]` | 문서 쓰기 키와 허용한 인덱스 목록을 담은 JSON 배열 |
| `TEXTQ_SEARCH_PROFILES` | 미설정 | [인덱스별 자연어 검색 규칙과 임베딩 설정](natural-search.ko.md)을 담은 최대 4 MiB의 JSON 파일 경로 |
| `TEXTQ_EMBEDDING_URL` | 미설정 | 자동 임베딩을 설정한 경우 필요한 전체 엔드포인트 URL입니다. HTTPS나 루프백 HTTP를 사용하세요. |
| `TEXTQ_EMBEDDING_KEY` | 미설정 | 지정한 임베딩 서버에만 전달할 선택 사항인 Bearer 토큰 |
| `TEXTQ_EMBEDDING_TIMEOUT_MS` | `2000` | 임베딩 요청 한 번당 시간 제한(1~120000밀리초)입니다. 문서를 저장할 때는 실패한 요청을 두 번까지 다시 보낼 수 있습니다. |
| `TEXTQ_URI` | 바이너리 `./data`, 이미지 `/data` | 데이터베이스 디렉터리 또는 객체 저장소 URI. 상대 경로는 작업 디렉터리를 기준으로 해석합니다. |
| `TEXTQ_ENCRYPTION_KEY` 또는 `TEXTQ_ENCRYPTION_KEY_FILE` | 미설정 | 키를 직접 지정하거나 파일로 전달해 LanceDB 객체 내용의 암호화를 켭니다. |
| `TEXTQ_REDIS_ENCRYPTION_KEY` 또는 `TEXTQ_REDIS_ENCRYPTION_KEY_FILE` | 미설정 | Redis 캐시에 사용할 키를 파생하는 전용 키입니다. 저장소 암호화와 별도로 설정할 수 있습니다. |
| `TEXTQ_CACHE_MEMORY_MIB` | `16` | 프로세스별 검색 결과 캐시에 할당할 메모리(0~4096 MiB)입니다. `0`으로 설정하면 메모리 캐시를 끕니다. |
| `TEXTQ_FILE_CACHE_MEMORY_MIB` | `64` | 객체 저장소에서 읽은 [인덱스 파일 일부](#파일-캐시)를 보관할 프로세스별 메모리(0~4096 MiB)입니다. `0`으로 설정하면 끕니다. |
| `TEXTQ_REDIS_URL` | 미설정 | 선택 사항인 Redis 또는 Valkey 공유 캐시의 주소입니다. 인증서를 검증하는 TLS 연결에는 `rediss://`, 평문 연결에는 `redis://`를 사용합니다. |
| `TEXTQ_CACHE_TTL_SECONDS` | `60` | 각 캐시에 결과를 저장한 시점부터 만료까지 걸리는 시간(1~86400초)입니다. |
| `TEXTQ_REDIS_TIMEOUT_MS` | `100` | Redis 작업 한 번당 시간 제한(1~10000밀리초)입니다. |
| `LANCE_LANGUAGE_MODEL_HOME` | 이미지 `/opt/textq/models` | `lindera/ko-dic/config.yml`을 담은 루트 디렉터리. 바이너리에서 한국어 형태소 검색을 쓸 때 직접 설정합니다. |
| `PORT` | `8080` | 프로세스가 속한 네트워크의 모든 IPv4 인터페이스에서 수신하는 HTTP 포트 |
| `TEXTQ_PORT` | `8080` | 제공된 Compose 파일에서만 사용하는 호스트 포트 |
| `TEXTQ_OPTIMIZE_AFTER_ROWS` | `500` | 아직 색인하지 않은 행이 이만큼 쌓이면 백그라운드에서 인덱스를 최적화합니다. `0`으로 설정하면 끕니다. [최적화](#인덱스-최적화)를 참고하세요. |
| `TEXTQ_OPTIMIZE_KEY` | 미설정 | [인덱스 최적화](#인덱스-최적화)만 할 수 있는 키입니다. 작업 큐와 예약 작업에 사용합니다. |
| `TEXTQ_OPTIMIZE_QUEUE` | 미설정 | 백그라운드 최적화를 시작할 [Cloud Tasks 큐](#cloud-tasks로-최적화-시작하기)입니다. `projects/<project>/locations/<location>/queues/<queue>` 형식으로 지정합니다. |
| `TEXTQ_OPTIMIZE_URL` | 미설정 | 큐가 호출할 서버의 기본 URL입니다. 큐를 사용할 때 필요합니다. HTTPS나 루프백 HTTP를 사용하세요. |
| `TEXTQ_OPTIMIZE_SERVICE_ACCOUNT` | 미설정 | 큐가 보낼 ID 토큰의 서비스 계정입니다. 호출할 서비스가 비공개일 때 필요합니다. |
| `TEXTQ_PRUNE_AFTER_HOURS` | `168` | 새 버전으로 교체된 지 이만큼 지난 [테이블 버전을 백그라운드에서 제거](#이전-버전-제거)합니다. 단위는 시간입니다. `0`으로 설정하면 모두 보존합니다. |
| `TEXTQ_PRELOAD_INDEXES` | 미설정 | [시작할 때 열어 둘](#시작할-때-인덱스-열기) 인덱스 이름입니다. 쉼표로 구분합니다. |
| `TEXTQ_SHUTDOWN_TIMEOUT_SECONDS` | `25` | 종료 신호를 받은 뒤 요청과 쓰기를 마칠 때까지 기다리는 시간(초)이며 최대 86,400입니다. [서버 종료](#서버-종료)를 참고하세요. |
| `RUST_LOG` | `lancedb_textq=info` | Rust 로그 필터입니다. 빈 값은 지정하지 않은 것으로 봅니다. [지표와 로그](#지표와-로그)를 참고하세요. |

### 키와 문서 공개 범위

격리된 로컬 테스트 환경에서 [예제 인덱스](../examples/index.json)의 관리자 키 한 개, 검색 키 두 개와 쓰기 키 한 개를 만들어 봅니다. 저장소 루트에서 같은 셸로 실행하세요.

```sh
export TEXTQ_MASTER_KEY="$(openssl rand -hex 32)"
export READER_KEY="$(openssl rand -hex 32)"
export OWNER_KEY="$(openssl rand -hex 32)"
export TEXTQ_SEARCH_KEYS="$(printf \
  '[{"key":"%s","indexes":["problems"]},{"key":"%s","indexes":["problems"],"subject":"author"}]' \
  "$READER_KEY" "$OWNER_KEY")"
export WRITER_KEY="$(openssl rand -hex 32)"
export TEXTQ_WRITE_KEYS="$(printf '[{"key":"%s","indexes":["problems"]}]' "$WRITER_KEY")"
```

역할과 관계없이 모든 키는 서로 달라야 하며 공백을 제외한 표시 가능한 ASCII 문자 16~512개를 사용합니다. 검색 키와 쓰기 키마다 올바른 인덱스 이름을 하나 이상 지정하세요. [예제 문서](../examples/documents.json)를 그대로 적재한 뒤 빈 검색어로 조회하면 `READER_KEY`로는 공개 문서 두 건이 나옵니다. `OWNER_KEY`는 `subject`가 `author`이므로 비공개 초안까지 총 세 건을 볼 수 있습니다.

`WRITER_KEY`는 신뢰하는 동기화 서비스에만 전달하세요. 이 키로 `problems`의 비공개 문서까지 교체하거나 삭제할 수 있고 새 버전의 공개 여부도 설정할 수 있습니다. 검색과 인덱스 관리는 허용되지 않습니다. 쓰기 키 설정에는 `key`와 `indexes`만 지정할 수 있습니다. Rust에서는 [`AppBuilder::writers`](#rust-애플리케이션에-포함하기)에 `Vec<WriteKey>`를 전달합니다.

`TEXTQ_OPTIMIZE_KEY`는 다른 사람이 볼 수 있는 곳에 키를 저장하는 작업 큐나 예약 작업에 사용합니다. 모든 인덱스의 최적화를 시작할 수 있으며, 이때 교체된 지 `TEXTQ_PRUNE_AFTER_HOURS`가 지난 [이전 버전도 제거](#이전-버전-제거)합니다. 문서 조회를 비롯한 다른 작업은 할 수 없습니다. Rust에서는 `AppBuilder::optimize_key`를 사용합니다.

키의 `subject`는 서버 설정에서 결정됩니다. 키를 가진 사람은 누구나 해당 키의 모든 권한을 쓸 수 있습니다. 관리자 키와 사용자별 키는 신뢰하는 백엔드에서 관리하세요. 인덱스 정의에 `access`를 생략하면 해당 인덱스에 접근할 수 있는 모든 검색 키로 삭제되지 않은 문서 전체를 조회할 수 있습니다. 검색 요청에서 `attributesToRetrieve`를 생략하면 원문 전체를 받을 수 있으므로 민감한 필드는 적재 전에 제외하세요.

운영 환경에서는 실행 환경이 제공하는 비밀 관리 도구를 사용하세요. 환경 변수 값, 변수가 치환된 Compose 설정, 인증 헤더와 문서 원문은 로그에 남기지 마세요. 검색 키나 쓰기 키를 교체할 때는 모든 서버에 새 키를 추가하고 클라이언트를 전환한 뒤 기존 키를 일괄 제거합니다. 관리자 키는 동시에 하나만 허용하므로 이 키를 사용하는 클라이언트와 교체 시점을 맞추세요.

### 저장 데이터 암호화

**새 전용 디렉터리나 객체 저장소의 빈 경로에서 시작하세요.** 저장소 키를 지정하지 않으면 TextQ는 LanceDB 객체를 평문으로 기록합니다. 키를 지정하면 객체 본문을 일정한 크기의 블록으로 나누고 블록마다 무작위 논스를 사용해 AES-256-GCM-SIV로 암호화합니다. 문서, 검색 인덱스, 역색인 목록, 트랜잭션, 매니페스트가 포함됩니다. 일반 LanceDB 클라이언트는 암호화한 파일을 직접 열 수 없으므로 TextQ를 통해 읽으세요. 노출되는 메타데이터와 보호 한계는 [암호화가 보호하는 범위](../SECURITY.ko.md#암호화가-보호하는-범위)를 참고하세요.

[`openssl rand -hex 32`](https://docs.openssl.org/3.5/man1/openssl-rand/)로 용도별로 서로 다른 32바이트 무작위 키를 생성해 출력을 비밀 관리 도구로 바로 전달하세요. 키는 정확히 64자리 16진수여야 합니다. 파일을 마운트해 전달하는 방식을 권장합니다. 파일 끝에는 LF나 CRLF가 한 번 올 수 있습니다. 키 값이나 파일 경로가 비어 있거나 같은 키에 값과 `_FILE` 경로를 모두 지정하면 시작에 실패합니다. 쓰지 않는 변수는 설정을 해제하세요. 키는 코드 저장소와 데이터베이스 밖에 보관하세요. HTTP 키를 바꿔도 설정한 저장소 키는 유지됩니다.

**Docker Compose**에서는 설정한 암호화 환경 변수를 컨테이너에 전달합니다. `_FILE` 값은 컨테이너 내부 경로이므로 [Compose 시크릿](https://docs.docker.com/compose/how-tos/use-secrets/)으로 파일을 마운트하세요. 아래 예시를 `compose.yaml` 옆에 `compose.encryption.yaml`로 저장합니다. 호스트 경로를 실제 위치로 바꾸고 UID `10001`에 읽기 권한이 있는지 확인하세요. 저장소 키에서 캐시 키를 파생하려면 Redis 전용 키 변수와 `textq_redis`가 들어간 두 설정을 제외합니다.

```yaml
services:
  textq:
    environment:
      TEXTQ_ENCRYPTION_KEY_FILE: /run/secrets/textq_storage
      TEXTQ_REDIS_ENCRYPTION_KEY_FILE: /run/secrets/textq_redis
    secrets: [textq_storage, textq_redis]
secrets:
  textq_storage:
    file: /etc/textq/keys/storage.hex
  textq_redis:
    file: /etc/textq/keys/redis.hex
```

[HTTP 키](#키와-문서-공개-범위)를 설정하고 암호화 키 값을 직접 받는 환경 변수는 설정하지 마세요. 새 볼륨에서 시작하도록 새 프로젝트 이름을 선택합니다. 이후에도 같은 프로젝트 이름과 두 설정 파일을 사용하세요.

```sh
docker compose -p textq-encrypted -f compose.yaml -f compose.encryption.yaml config --quiet
docker compose -p textq-encrypted -f compose.yaml -f compose.encryption.yaml up -d --build
```

**시작과 복구** — 모든 서버에서 같은 저장소 키를 사용하세요. TextQ는 시작할 때 루트의 `.textq-storage-v1`을 확인합니다. 암호화를 켜고 빈 경로에서 처음 시작하면 이 파일을 만듭니다. 평문 저장소는 처음 쓸 때 저장 방식을 기록하므로, 이 파일이 없는 기존 평문 저장소도 읽기 전용으로 열 수 있습니다. 저장소 키가 없거나 틀리면 암호화한 저장소를 열 수 없습니다. 이전 버전의 서버가 암호화한 저장소에 쓰지 않도록 하세요.

이 파일을 포함해 디렉터리나 경로 전체를 백업하세요. 암호화한 저장소에서는 이 파일에 데이터베이스별 키가 암호화되어 있습니다. 복원할 때는 이 파일과 함께 각 객체의 원래 상대 경로도 유지하세요. 백업마다 해당 저장소 키를 별도로 안전하게 보관하세요. 잃어버린 키는 TextQ에서 복구할 수 없습니다.

**저장 공간과 읽기** — 64KiB 크기의 각 암호화 블록에는 최대 65,508바이트의 내용과 인증 태그·논스 28바이트가 들어갑니다. 마지막 블록은 더 짧을 수 있습니다. 파일 일부만 읽을 때도 해당 구간의 블록 전체를 가져오므로 작은 범위를 읽으면 평문 저장소보다 전송량이 늘 수 있습니다. 실제 검색 패턴으로 지연 시간과 전송량을 측정하세요.

**데이터 이전과 저장소 키 교체** — TextQ는 데이터를 자동으로 이전하거나 기존 위치에서 키를 교체하지 않습니다. 암호화 설정을 바꾸려면 새로운 빈 URI와 원하는 키로 별도 서버를 시작하세요. 문서 버전, 삭제 이력, 접근 규칙과 읽기 권한을 유지하며 [원본 데이터로 인덱스를 재구축](#복구와-인덱스-재구축)합니다. 최신 쓰기까지 반영하고 공개 문서와 비공개 문서의 검색 결과를 비교하세요. 삭제된 문서가 계속 숨겨지는지, 재시작 후에 정상적으로 읽히는지 확인한 뒤 클라이언트를 전환하세요. 기존 객체와 과거 버전, 백업의 암호화 상태는 바뀌지 않습니다.

**Rust 애플리케이션**에서는 `EncryptionConfig::from_env()?`를 호출하거나 `EncryptionConfig::new(storage, redis)?`에 `Option<&str>` 형식의 16진수 키 두 개를 전달합니다. 반환값을 [`AppBuilder::encryption`](#rust-애플리케이션에-포함하기)에 넘기세요. 지정하지 않으면 평문 저장소를 사용합니다.

### 검색 결과 캐시

하이브리드 검색이 임베딩 서버를 호출하면 검색어 벡터도 같은 메모리 한도, TTL과 암호화된 Redis 캐시를 사용합니다. 데이터셋, 벡터 정의, 입력 텍스트, 인코더 설정별로 키를 구분합니다. 결과 페이지 키에는 자연어 옵션과 규칙 버전도 반영합니다. 임베딩 서버의 일시적인 장애로 반환한 키워드 검색 결과는 캐시하지 않습니다. 배포와 데이터 처리 시 주의 사항은 [자연어 검색](natural-search.ko.md)을 참조하세요.

TextQ는 캐시를 조회하기 전에 권한과 검색 조건을 확인하고 최신 테이블 스냅샷을 엽니다. 따라서 GCS에서 버전을 조회하는 작업은 남습니다. 데이터베이스, 인덱스, 스냅샷, 읽기 권한, 정규화한 `q`, 구조화된 `query`, 검색 대상 필드, 필터, 집계 설정, 정렬, 선택한 응답 필드, 페이지, 오타 보정 설정에 따라 캐시 키를 구분합니다. 문서를 비공개로 바꾸는 등 인덱스에 변경이 생기면 테이블 버전이 올라갑니다. 이후 검색에서는 해당 인덱스의 이전 버전에서 얻은 결과를 모두 건너뜁니다. 이전 캐시 항목은 자동으로 만료됩니다.

`/multi-search`의 개별 질의를 포함해 검색마다 로컬 메모리(L1)를 먼저 확인합니다. 결과가 없으면 설정에 따라 Redis(L2)를 조회합니다. Redis에서 찾은 결과도 L1에 저장합니다. 캐시에 결과가 없거나 Redis 응답 시간이 제한을 넘기면 LanceDB를 검색합니다. 검색에 성공한 결과 중 JSON 크기가 256 KiB 이하인 것만 캐시합니다. 두 캐시를 모두 끄려면 `TEXTQ_CACHE_MEMORY_MIB=0`으로 설정하고 `TEXTQ_REDIS_URL`은 지정하지 마세요.

L1을 켜면 한 서버에서 같은 페이지를 동시에 요청해도 한 번만 조회합니다. 메모리 예산은 직렬화된 페이지 크기와 항목별 부가 비용을 기준으로 계산합니다. 검색 엔진과 처리 중인 요청에 필요한 메모리는 별도로 확보하세요. Redis 오류나 시간 초과가 발생하면 1초 동안 Redis 조회를 건너뜁니다. 연결은 별도의 5초 제한을 두고 백그라운드에서 맺습니다. 검색 요청은 연결을 최대 `TEXTQ_REDIS_TIMEOUT_MS`까지만 기다린 뒤 LanceDB를 검색합니다. TLS 핸드셰이크가 오래 걸려도 연결 작업은 계속되므로 이후 검색부터 Redis를 사용할 수 있습니다. `rediss://`를 사용하면 서버를 시작할 때 첫 연결을 함께 준비합니다.

Redis에 저장하는 값은 항상 암호화합니다. TextQ는 캐시 식별자를 해시하는 키와 저장할 값을 암호화하고 무결성을 검증하는 키를 따로 파생합니다. 아래 순서에서 처음 설정된 키를 사용합니다.

1. `TEXTQ_REDIS_ENCRYPTION_KEY` 또는 해당 키 파일
2. `TEXTQ_ENCRYPTION_KEY` 또는 해당 키 파일
3. `TEXTQ_MASTER_KEY`

여러 서버에서 결과를 공유하려면 데이터베이스 URI, Redis 주소와 실제로 선택되는 키가 같아야 합니다. 선택된 키가 바뀌면 새 캐시 네임스페이스를 사용합니다. 기존 항목은 제거되거나 만료될 때까지 남습니다. 캐시 키만 교체하려면 모든 서버에서 Redis 전용 키를 바꾸고 재시작하세요. 연결을 보호하고 인증 정보가 포함된 URL은 비밀 관리 도구로 주입하세요.

#### 파일 캐시

검색 결과 캐시는 인덱스가 그대로일 때 같은 검색을 반복해야 효과가 있습니다. 그 밖의 검색을 위해 TextQ는 GCS, S3 등 객체 저장소에서 읽은 인덱스 파일의 일부를 메모리에 보관합니다. 이 파일들은 바뀌지 않으므로 문서를 저장한 뒤에도 그대로 쓸 수 있고 만료되지 않습니다. 여러 요청이 같은 부분을 동시에 읽으려 하면 저장소에서 한 번만 읽습니다. 검색할 때마다 최신 버전은 계속 확인합니다. 확인하는 동안 이미 알고 있는 버전에서 검색을 시작하고, 인덱스가 바뀌었으면 새 버전에서 다시 검색합니다. 로컬 디렉터리는 운영체제가 이미 파일을 캐시하므로 이 캐시를 쓰지 않습니다.

문서 10,000개를 넣고 저장소 요청마다 30ms가 걸리게 한 로컬 테스트에서, 처음 찾는 단어 하나를 검색하는 시간은 이 캐시가 있을 때 77ms, 없을 때 138ms였습니다. `TEXTQ_FILE_CACHE_MEMORY_MIB`는 인덱스 크기와 서버 메모리에 맞게 조정하세요. 문서를 저장하지 않는데도 `textq_file_reads_total`의 `storage` 값이 `memory` 값만큼 빠르게 늘면 캐시를 키우는 것이 도움이 될 수 있습니다. 저장 데이터를 암호화해도 이 캐시는 복호화한 데이터를 프로세스 메모리에 보관합니다.

#### Redis 또는 Valkey 연결하기

1. 쓰기가 가능한 단일 Redis 또는 Valkey 엔드포인트를 선택합니다. TextQ는 클러스터 모드를 지원하지 않습니다. 클러스터 모드가 꺼진 기존 [Memorystore for Valkey 인스턴스](https://docs.cloud.google.com/memorystore/docs/valkey/connect-instance)를 쓴다면 TextQ에서 사설망을 통해 **기본 엔드포인트(primary)**에 접근할 수 있는지 확인하세요. 다른 서비스와 공유하기 전에 여유 메모리와 키 제거 정책도 점검합니다.
2. 테스트 프로세스 한 대에 `TEXTQ_REDIS_URL`을 설정합니다. 예를 들어 TLS를 지원하는 서버라면 `rediss://cache.example.org:6379/0`처럼 실제 연결 방식과 포트에 맞게 지정합니다. Compose는 캐시 설정을 TextQ에 전달하며 Redis 서버는 별도로 준비해야 합니다.
3. 테스트 프로세스에 일시적으로 `TEXTQ_CACHE_MEMORY_MIB=0`을 설정하고 재시작합니다. 관리자 키로 작은 결과를 반환하는 같은 검색을 만료 시간 안에 반복하세요. 인덱스가 바뀌지 않았다면 새 질의에 `x-textq-cache: miss`가, 다음 요청에는 `x-textq-cache: redis`가 반환됩니다. 메모리 할당량을 복원하고 재시작하면 `memory` 적중도 확인할 수 있습니다. 트래픽을 늘리기 전에 지연 시간과 키 제거 건수를 살펴보세요.

`x-textq-cache` 헤더는 관리자 검색에만 반환됩니다. 질의별로 `memory`, `redis`, `miss`, `bypass` 중 하나를 요청 순서대로 쉼표로 구분해 표시합니다. 로컬 캐시만 사용하려면 `TEXTQ_REDIS_URL`을 제거하고 재시작합니다. 공유 Redis의 데이터는 그대로 두세요.

예를 들어 [빠른 시작](../README.ko.md)을 마친 후 **TextQ 컨테이너에서 접근할 수 있는 주소**를 설정하세요. 아래 예시의 호스트는 사용 중인 신뢰할 수 있는 TLS 엔드포인트로 교체합니다.

```sh
export TEXTQ_REDIS_URL=rediss://cache.example.org:6379/0
export TEXTQ_CACHE_MEMORY_MIB=16
export TEXTQ_CACHE_TTL_SECONDS=60
docker compose up -d --build textq
```

## 단일 호스트에서 실행하기

### Docker Compose

위에서 설정한 환경 변수로 서비스를 실행하고 프로세스가 응답하는지 확인합니다.

```sh
export TEXTQ_PORT=8080
export URL="http://127.0.0.1:$TEXTQ_PORT"
docker compose config --quiet
docker compose up --build -d
docker compose ps
curl -fsS --retry 10 --retry-connrefused "$URL/health"
```

빈 데이터베이스에서 현재 셸의 키를 사용해 [예제 인덱스를 만들고](api.ko.md#인덱스-만들기) [문서를 적재합니다](api.ko.md#문서-삽입과-교체). 두 검색 키로 같은 질의를 보낸 뒤 결과의 `total`을 비교해 공개 범위를 확인하세요.

```sh
(
  for key in "$READER_KEY" "$OWNER_KEY"
  do
    printf 'Authorization: Bearer %s\n' "$key" |
      curl -fsS -H @- -H 'Content-Type: application/json' \
        "$URL/indexes/problems/search" -d '{"q":""}'
    printf '\n'
  done
)
```

기본 설정에서는 호스트의 루프백 주소에만 HTTP 포트를 열고 `textq-data` 볼륨을 `/data`에 마운트합니다. [이미지](../Dockerfile)의 실행 사용자와 그룹 ID는 모두 `10001`입니다. 호스트 디렉터리를 직접 연결한다면 이 사용자에게 필요한 권한을 부여하세요. 이미지의 상태 검사는 컨테이너 안에서 `lancedb-textq healthcheck`를 실행해 `/health`를 호출합니다. 결과는 `docker compose ps`에서 확인할 수 있습니다. 재시작할 때 같은 Compose 프로젝트 이름을 사용해야 합니다. 프로젝트가 달라지면 새 볼륨을 선택해 기존 인덱스가 보이지 않을 수 있습니다.

`docker compose down`으로 서비스를 종료하고 컨테이너를 제거해도 이름 있는 볼륨은 유지됩니다. **`--volumes`를 추가하면 프로젝트의 데이터 볼륨도 삭제됩니다.** [Docker 종료 옵션](https://docs.docker.com/reference/cli/docker/compose/down/)을 참고하세요. Compose 명령을 실행할 때마다 설정을 검증하므로 `TEXTQ_MASTER_KEY`를 계속 사용할 수 있어야 합니다.

### 바이너리 실행과 한국어 사전

먼저 [빌드에 필요한 도구](../CONTRIBUTING.ko.md)를 준비하고 키를 설정하세요. Compose가 이미 실행 중이라면 바이너리에 다른 `PORT` 값을 지정합니다. 바이너리는 `0.0.0.0`에서 수신하므로 호스트의 외부 접근을 제한해야 합니다. 원격 접근이 필요하면 신뢰할 수 있는 프록시에서 TLS와 요청 제한을 적용하세요.

```sh
export TEXTQ_URI="$PWD/data"
export LANCE_LANGUAGE_MODEL_HOME="$PWD/.models"
./scripts/install-ko-dic.sh
cargo run --release --locked
```

[설치 스크립트](../scripts/install-ko-dic.sh)는 Python 3으로 다운로드한 파일의 체크섬을 검증하고 사전의 절대 경로를 기록합니다. 실행 시 사용할 위치에 바로 설치하세요. 기존 디렉터리를 덮어쓸 수 없다는 메시지가 나오면 새 모델 루트를 지정해 다시 설치합니다. 모든 서버에서 같은 사전을 사용하세요. 이미지에는 사전이 포함돼 있습니다. 부분 문자열과 한글 초성, `simple`을 사용한 본문 검색은 사전 없이도 가능합니다.

사전이 쓰는 메모리를 미리 계산해 두세요. `ko-dic`을 쓰는 본문 필드마다 사전을 따로 읽으며, 그 인덱스를 검색하거나 최적화하는 서버마다 약 115MiB가 필요합니다. 최적화하는 동안에는 사본이 더 필요합니다. 짧은 문서 200개를 넣은 로컬 테스트에서 이런 필드가 하나인 서버는 약 300MiB를 썼고 최적화 중에는 최대 600MiB까지 늘었습니다. 필드가 세 개일 때는 약 560MiB, 최대 1,020MiB였습니다. 다른 서버가 인덱스를 삭제하거나 다시 만들면 그 인덱스에 요청이 오는 즉시, 요청이 없으면 15분 안에 이 메모리를 비웁니다.

기본 빌드는 GCS와 S3를 지원합니다. 로컬 저장소만 쓰려면 `cargo run --release --locked --no-default-features --features jemalloc`을 사용하세요.

### 시작할 때 인덱스 열기

서버는 인덱스가 필요한 첫 요청이 왔을 때 인덱스를 열고 색인과 사전을 읽습니다. 저장소 요청마다 30밀리초가 걸리는 로컬 테스트에서 첫 검색은 약 540밀리초, 그다음 검색은 34밀리초가 걸렸습니다. 그사이에 온 요청도 같은 작업이 끝나기를 기다립니다. 이 작업을 서버를 시작할 때 미리 하려면 항상 필요한 인덱스를 지정하세요.

```sh
TEXTQ_PRELOAD_INDEXES=problems,articles
```

그러면 같은 테스트에서 첫 검색이 140밀리초로 줄었습니다. 서버는 이 인덱스를 모두 연 뒤에 연결을 받으므로, Cloud Run 같은 실행 환경은 그 전에 새 인스턴스로 요청을 보내지 않습니다. 최대 30초까지 걸립니다. 인덱스가 아직 없거나 저장소가 응답하지 않으면 로그에 `cannot open index yet`을 남기고 그대로 시작합니다. 지정한 인덱스는 모두 시작할 때부터 [사전이 쓰는 메모리](#바이너리-실행과-한국어-사전)를 차지합니다.

### 서버 종료

Ctrl+C나 `SIGTERM`을 받으면 TextQ는 새 연결을 받지 않고 처리 중인 요청을 마칩니다. 클라이언트 연결이 이미 끊긴 쓰기 작업도 끝날 때까지 기다립니다. `TEXTQ_SHUTDOWN_TIMEOUT_SECONDS`(기본 25초)가 지나면 작업이 남아 있어도 경고를 기록하고 종료합니다.

실행 환경이 프로세스를 강제로 종료하기까지의 시간은 이 값보다 길어야 합니다. 제공된 Compose 파일은 30초를 허용하며 Kubernetes의 기본값도 30초입니다. Cloud Run은 10초만 허용하므로 이 변수를 `8`로 설정하세요. 중단된 쓰기는 같은 버전으로 다시 보내도 안전합니다.

[백그라운드 최적화](#인덱스-최적화)는 바로 멈춥니다. `optimize` 요청은 종료 약 2초 전까지 계속할 수 있고, 그때도 끝나지 않으면 HTTP 503과 `busy` 코드를 받습니다. 어느 쪽도 문제를 일으키지 않으며 다른 서버가 곧바로 이어받을 수 있습니다. 백그라운드 작업은 이후 쓰기가 있으면 처음부터 다시 실행됩니다.

### Rust 애플리케이션에 포함하기

`AppBuilder`는 바이너리와 같은 서비스를 만듭니다. URI와 관리자 키를 제외한 설정은 모두 선택 사항입니다. `AppBuilder::from_env()?`를 사용하면 위의 환경 변수를 읽습니다.

```rust
use std::time::Duration;
use lancedb_textq::{AppBuilder, CacheConfig, EncryptionConfig};

let app = AppBuilder::new("./data", master_key)
    .readers(readers)
    .writers(writers)
    .cache(CacheConfig::default())
    .encryption(EncryptionConfig::from_env()?)
    .build()
    .await?;
axum::serve(listener, app.router())
    .with_graceful_shutdown(shutdown)
    .await?;
// 쓰기는 연결이 끊긴 뒤에도 계속됩니다.
app.drain(Duration::from_secs(25)).await;
```

종료를 시작할 때 `app.begin_shutdown(limit)`를 먼저 호출하세요. 백그라운드 작업이 바로 끝납니다. `drain`만 호출하면 마지막 연결이 닫힌 뒤에야 끝납니다.

인덱스를 [최적화](#인덱스-최적화)하고 [이전 버전을 제거](#이전-버전-제거)하는 시점과 방법을 바꾸려면 `AppBuilder::maintenance`에 `MaintenanceConfig`를 전달하세요. [시작할 때 열](#시작할-때-인덱스-열기) 인덱스는 `AppBuilder::preload`로 지정합니다.

세 가지는 라우터가 아니라 서버 프로그램에 있습니다. 긴 검색어는 재귀가 깊어질 수 있어 스레드마다 8 MiB 스택을 쓰고, 20초 동안 데이터를 전혀 받지 않는 연결은 닫습니다. Tokio 런타임에 `thread_stack_size`를 지정하고, 멈춘 연결은 애플리케이션의 서버에서 제한하세요. glibc를 쓰는 Linux에서는 메모리 할당에 [jemalloc](https://crates.io/crates/tikv-jemallocator)도 사용합니다. CPU 네 개를 쓴 로컬 테스트에서 초당 검색 수가 1.5배로 늘었습니다. 이 의존성은 기본 기능인 `jemalloc`이 추가합니다. 한 번의 빌드에는 jemalloc을 한 버전만 넣을 수 있으므로, 애플리케이션이 다른 버전을 쓴다면 TextQ에 `default-features = false`와 `features = ["gcs", "s3"]`를 지정하세요.

기존 함수 `app`, `app_with_cache`, `app_with_encryption`, `app_with_write_keys`, `app_with_profiles`도 계속 사용할 수 있으며 라우터만 반환합니다.

## 객체 저장소와 서버리스 환경

전용 경로를 지정하고 모든 서버에서 같은 URI, 키 설정과 사전을 사용합니다. 서비스 계정에 필요한 객체 읽기, 목록 조회, 생성과 삭제 권한을 부여하세요. 저장소 자격 증명은 실행 환경에서 주입합니다. 공급자별 옵션은 [Lance 객체 저장소 설정](https://lance.org/guide/object_store/)에서 확인할 수 있습니다.

**서버 프로세스**에 저장소 한 곳을 설정합니다. Google Cloud Storage를 쓸 경우 아래 예시의 버킷 이름을 바꾸세요.

```sh
export TEXTQ_URI=gs://example-bucket/textq
```

S3 호환 서비스는 실제 엔드포인트와 리전에 맞게 지정합니다.

```sh
export TEXTQ_URI=s3://example-bucket/textq
export AWS_ENDPOINT=https://s3.example.org
export AWS_REGION=us-east-1
```

제공된 Compose 서비스는 호스트의 TextQ 인증, 암호화와 캐시 설정을 컨테이너로 전달합니다. 다른 URI를 사용하려면 `compose.yaml`과 함께 아래와 같은 `compose.storage.yaml`을 적용하고, 공급자별 설정과 런타임 자격 증명도 명시적으로 전달하세요.

```yaml
services:
  textq:
    environment:
      TEXTQ_URI: "${TEXTQ_URI:?Set a storage URI}"
```

`docker compose -f compose.yaml -f compose.storage.yaml config --quiet`로 두 파일을 합친 설정을 검증하세요. 이후 Compose 명령에도 동일한 파일 옵션을 사용합니다. URI를 바꾸면 다른 데이터베이스에 연결되며 기존 데이터는 원래 위치에 남습니다.

### 저장소 요구 사항

저장소는 읽기와 목록 조회의 일관성을 보장해야 하며, 같은 경로에 객체가 없을 때만 생성하는 작업을 원자적으로 지원해야 합니다. 각 프로세스는 GCS나 S3에 처음 쓰기 전에 설정한 경로 아래 `.textq-write-check-<UUID>`를 생성합니다. 같은 경로에 두 번째 조건부 생성을 시도해 거부되는지 확인한 뒤 검사 객체를 삭제합니다. 읽기 요청에서는 검사하지 않습니다. 저장소가 조건을 무시하고 덮어쓰면 해당 요청의 테이블 쓰기를 중단합니다. 이 검사만으로 동시 쓰기의 안전성을 보장할 수는 없습니다.

Cloud Run에서는 `gs://` URI를 직접 사용하세요. [실행 환경 문서](https://docs.cloud.google.com/run/docs/container-contract)에 설명된 대로 컨테이너의 쓰기 가능한 파일 시스템에 저장한 데이터는 인스턴스 종료 시 사라집니다. `PORT`는 Cloud Run이 지정하게 두고 [`TEXTQ_SHUTDOWN_TIMEOUT_SECONDS=8`](#서버-종료)을 설정합니다. 비공개 서비스라면 [Cloud Run ID 토큰](https://docs.cloud.google.com/run/docs/authenticating/service-to-service)은 `X-Serverless-Authorization` 헤더로, TextQ 키는 `Authorization` 헤더로 보냅니다. 두 헤더 모두 값 앞에 `Bearer `를 붙입니다.

서비스의 [동시 요청 수](https://docs.cloud.google.com/run/docs/about-concurrency)는 `--concurrency`로 지정하세요. Cloud Run의 기본 한도는 인스턴스 하나에 요청 80개 이상이지만, 인스턴스는 [검색 키 요청을 한 번에 16개](api.ko.md#동시-처리와-시간-제한)만 처리합니다. 나머지는 0.5초를 기다린 뒤 `busy`를 받습니다. 주로 검색하는 서비스라면 `--concurrency=16`부터 시작하세요. 그러면 Cloud Run이 대신 인스턴스를 늘립니다.

로컬에서는 파일 시스템, GCS XML API 에뮬레이터와 S3 호환 RustFS를 검증했습니다. 실제 서비스로 전환하기 전에 사용하려는 저장소에서 대표 데이터와 동시 쓰기를 테스트하세요. [벤치마크 가이드](benchmark.ko.md)에서 로컬 결과와 Cloud Run 및 GCS 실측 방법을 따로 확인할 수 있습니다.

## 쓰기와 인덱스 관리

- **동시 쓰기**는 Lance 커밋을 통해 조정합니다. 한 프로세스는 인덱스마다 한 번에 하나씩 커밋합니다. 그동안 들어온 요청은 기다렸다가 다음 커밋을 함께 쓰며, `applied`와 `ignored`는 요청별로 따로 반환합니다. 프로세스 간에는 선언된 문서 키로 병합 충돌을 감지하고 재시도할 수 있는 충돌을 다시 처리합니다. Lance의 키 선언만으로 중복을 막을 수 없으므로 모든 쓰기는 TextQ API를 사용하세요.
- **재시도**할 때는 원래의 문서 ID, 내용과 `_version`을 유지하세요. 삭제를 포함한 변경마다 원본에서 ID별로 증가하는 양의 정수를 할당합니다. 같거나 낮은 버전은 무시합니다. 더 높은 버전이 하나도 없는 요청은 커밋하지 않으므로 캐시에 저장된 검색 결과도 그대로 쓸 수 있습니다. 더 높은 버전으로 쓰면 삭제된 문서도 복원할 수 있습니다.
- **커밋**은 문서 수와 관계없이 저장소에 여러 번 요청합니다. 함께 바뀐 문서는 최대 1,000건까지 한 요청으로 보내세요. 저장소 요청마다 30ms가 걸리는 로컬 테스트에서, 문서를 한 건씩 보내는 클라이언트 여덟 개는 초당 23건을 저장했습니다. 한 요청에 여덟 건씩 보내는 클라이언트는 하나만으로 초당 46건을 저장했습니다.
- **최초 색인 생성**은 첫 데이터 커밋 이후에 진행합니다. 이때 다른 서버의 검색 요청에 HTTP 503이 반환될 수 있습니다. 커밋 직후 쓰기 서버가 중단되면 원래 배치를 다시 보내거나 `optimize`를 실행해 색인을 완성하세요. 같은 배치를 다시 보냈을 때 모든 문서가 `ignored`로 집계돼도 정상입니다. 클라이언트 연결이 끊겨도 쓰기는 중단되지 않습니다.

### 인덱스 최적화

쓰기는 바로 검색되지만 검색할 때마다 아직 색인하지 않은 행을 모두 훑고, 작은 쓰기마다 읽을 파일이 늘어납니다. 저장소 요청마다 30밀리초가 걸리는 로컬 테스트에서 문서 한 건짜리 쓰기가 1,500번 쌓이자 새 프로세스의 첫 검색이 1.0초에서 2.7초로 느려졌습니다. 최적화는 이 파일들을 합치고 색인을 갱신합니다.

**TextQ는 이 작업을 백그라운드에서 실행합니다.** 쓰기가 있으면 1분 뒤에 서버가 인덱스를 확인합니다. 색인하지 않은 행이 `TEXTQ_OPTIMIZE_AFTER_ROWS`(기본값 500) 이상이면 최적화합니다. 서버는 한 번에 인덱스 하나만 작업하고, 인덱스 하나는 한 번에 서버 한 대만 작업합니다. 서버는 테이블 옆에 작은 객체 `.textq-optimize-<index>`를 만들어 작업을 맡았음을 표시합니다. 작업 중에 서버가 비정상 종료되면 5분 뒤에, [정상 종료](#서버-종료)되면 곧바로 다른 서버가 이어받을 수 있습니다. 그동안 읽기와 쓰기는 계속되지만 해당 서버의 CPU와 메모리를 나눠 씁니다. 서버는 마지막 작업에 걸린 시간의 9배만큼 쉬므로 인덱스가 커져도 계속 작업에만 매달리지 않습니다.

서버는 자신이 쓰기를 처리한 인덱스만 확인합니다. 대량 적재 후에는 기다리지 말고 `optimize`를 직접 호출하세요. 요청은 작업이 끝날 때까지 기다리므로 클라이언트와 프록시의 시간 제한을 충분히 확보하세요. 성공하면 [API](api.ko.md#인덱스-최적화)가 `{"status":"ok"}`를 반환합니다.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -X POST -H @- "$URL/indexes/problems/optimize"
```

**Cloud Run에서는 이 작업에 CPU를 할당할 방법을 정해야 합니다.** 기본값인 요청 기반 과금에서는 [요청을 처리하는 동안에만 CPU가 할당되므로](https://docs.cloud.google.com/run/docs/configuring/billing-settings) 백그라운드 작업이 멈춥니다. 다음 중 하나를 선택하세요.

- [Cloud Tasks](#cloud-tasks로-최적화-시작하기)로 작업을 시작합니다. 그러면 작업이 요청 안에서 실행되고, 전용 서비스로 분리할 수도 있습니다.
- `--no-cpu-throttling`으로 서비스를 인스턴스 기반 과금으로 바꿉니다.
- `TEXTQ_OPTIMIZE_AFTER_ROWS=0`을 설정하고, 예약 작업에서 인덱스마다 몇 분 간격으로 `optimize?minUnindexedRows=500`을 호출합니다. 그러면 작업이 요청 안에서 실행됩니다. 기준에 못 미치거나 다른 서버가 작업 중이면 `{"status":"skipped"}`를 반환합니다. Cloud Scheduler는 ID 토큰을 추가할 때 [`Authorization` 헤더를 덮어쓰므로](https://docs.cloud.google.com/scheduler/docs/reference/rest/v1/projects.locations.jobs) `TEXTQ_OPTIMIZE_KEY`는 `X-TextQ-Key` 헤더로 보내세요.

[`stats`](api.ko.md#인덱스-목록-통계-삭제)의 `unindexedRows`와 지표 `textq_automatic_optimizations_total`을 확인하세요. 색인하지 않은 행이 계속 늘어나면 로그에서 `cannot optimize index`와 `cannot queue an optimization`을 찾아보세요.

#### Cloud Tasks로 최적화 시작하기

큐를 설정하면 서버가 직접 기다렸다가 작업하지 않습니다. 쓰기가 있으면 현재 1분 구간이 끝난 뒤 `optimize?minUnindexedRows=500`을 호출하도록 [Cloud Tasks](https://docs.cloud.google.com/tasks/docs/creating-http-target-tasks)에 요청합니다. 인덱스와 1분 구간마다 모든 쓰기와 서버가 작업 하나를 함께 사용합니다. 호출받은 서버는 색인하지 않은 행이 충분히 쌓였으면 최적화합니다. 최적화를 마쳤거나 다른 작업을 기다려야 하면 그동안 들어온 쓰기를 위해 확인 작업을 하나 더 등록합니다.

한 번에 하나만 호출하고 재시도 횟수를 제한하도록 큐를 만드세요.

```sh
gcloud tasks queues create textq-optimize --location="$REGION" \
  --max-concurrent-dispatches=1 --max-attempts=5
```

그런 다음 이 데이터베이스를 사용하는 모든 TextQ 서비스에 다음 변수와 같은 값의 `TEXTQ_OPTIMIZE_KEY`를 설정합니다.

```sh
TEXTQ_OPTIMIZE_QUEUE="projects/$PROJECT/locations/$REGION/queues/textq-optimize"
TEXTQ_OPTIMIZE_URL="https://textq-optimizer-example.run.app"
TEXTQ_OPTIMIZE_SERVICE_ACCOUNT="textq-tasks@$PROJECT.iam.gserviceaccount.com"
```

- **호출할 서비스**는 같은 서비스여도 되고, 이미지, 저장소와 설정이 같은 두 번째 서비스로 분리해도 됩니다. 분리하면 최적화가 검색과 쓰기의 CPU와 메모리를 쓰지 않습니다. Cloud Run은 기본적으로 [5분 뒤에](https://docs.cloud.google.com/run/docs/configuring/request-timeout) 요청을 끝내므로 `--timeout=1800`을 지정하세요. 인스턴스는 하나면 충분하므로 `--max-instances=1`을 사용합니다.
- **권한:** TextQ를 실행하는 서비스 계정에는 큐의 `roles/cloudtasks.enqueuer`와, ID 토큰에 서명할 계정의 `roles/iam.serviceAccountUser`가 필요합니다. ID 토큰에 서명할 계정에는 호출할 서비스의 `roles/run.invoker`가 필요합니다. `TEXTQ_OPTIMIZE_URL`은 토큰의 대상(audience)으로도 쓰이므로 `run.app` 주소를 사용하세요.
- **키는 작업에 저장됩니다.** 큐에 작업을 만들 수 있는 사람은 [작업의 헤더도 볼 수 있습니다](https://docs.cloud.google.com/tasks/docs/access-control). 그래서 TextQ는 관리자 키를 넣지 않으며, `TEXTQ_OPTIMIZE_KEY`가 없으면 시작하지 않습니다.
- **쓰기는 큐의 응답을** 서버와 인덱스마다 1분에 한 번만, 최대 3초까지 기다립니다. 큐가 응답하지 않아도 쓰기는 성공합니다. 그 1분이 지난 뒤 다음 쓰기가 다시 요청합니다.

TextQ는 메타데이터 서버에서 액세스 토큰을 받으므로 이 기능은 Google Cloud에서만 동작합니다. 다른 환경에서는 직접 운영하는 큐의 소비자가 `X-TextQ-Key` 헤더와 함께 같은 요청을 보내면 됩니다. 여러 번 또는 동시에 호출해도 문제가 없습니다.

### 이전 버전 제거

변경을 커밋할 때마다 테이블 버전이 하나씩 추가됩니다. 이전 버전에는 교체하거나 삭제한 문서와 교체된 색인 파일이 남아 있습니다. 문서 10,000개를 넣은 로컬 테스트에서 500개씩 바꾸고 최적화하는 일을 열두 번 반복하자 저장 공간이 15 MiB에서 138 MiB로 늘었습니다.

**TextQ는 교체된 지 7일이 지난 버전을 백그라운드에서 제거합니다.** 기간은 `TEXTQ_PRUNE_AFTER_HOURS`로 바꿉니다. 인덱스가 온종일 바뀐다면 짧게 지정해 저장 공간을 아낄 수 있습니다. `0`이면 모든 버전을 보존합니다. 제거한 버전은 복원할 수 없으므로 가장 오래 걸리는 검색 시간과 되돌아가야 할 수 있는 기간보다 길게 지정하세요.

이 작업은 [백그라운드 최적화](#인덱스-최적화)에 포함되며, 색인하지 않은 행이 적어도 실행됩니다. 인덱스에 쓰기를 처리한 서버가 쓰기 뒤에 한 번, 그리고 실행되는 동안 몇 분마다 오래된 버전을 찾습니다. 큐나 예약 작업을 쓴다면 `optimize?minUnindexedRows=500` 요청이 이 일을 합니다. 기간이 지난 뒤 그 7분의 1(기본값이면 하루)이 더 지난 버전이 생기면 제거를 시작하고, 한 번에 서버 한 대만 제거합니다. 로그에서 `removed old versions`와 `cannot remove old versions`를 확인하세요.

첫 자동 실행 전이거나, 예약 작업 없이 `TEXTQ_OPTIMIZE_AFTER_ROWS=0`을 쓰는 경우처럼 직접 제거하려면 다음과 같이 요청합니다.

```sh
printf 'Authorization: Bearer %s\n' "$TEXTQ_MASTER_KEY" |
  curl -fsS -X POST -H @- "$URL/indexes/problems/prune?olderThanHours=168"
```

이 요청은 7일 전에 이미 새 버전으로 교체된 버전을 모두 제거하고 제거한 버전 수와 바이트 수를 반환합니다. 그 뒤로 한 번이라도 최신이었던 버전은 남으므로, 마지막 쓰기 직전에 시작한 검색도 끝까지 진행됩니다. 제거할 때 모든 버전의 메타데이터를 읽기 때문에 버전이 수천 개 쌓인 인덱스는 첫 실행이 오래 걸릴 수 있습니다. 그동안에도 쓰기는 계속됩니다. 어떤 버전에도 속하지 않는 파일은 다른 서버가 아직 커밋하는 중일 수 있어 최소 7일 동안 보존합니다.

문서를 삭제하면 버전을 담은 삭제 기록이 남고 최적화해도 유지됩니다. 삭제한 문서는 더 이상 결과에 나오지 않지만 **최적화하고 이전 버전을 제거한 뒤에도 내용이 저장소에 남을 수 있습니다.** Lance는 행에 삭제 표시만 하고, 큰 데이터 파일은 행의 10분의 1이 사라진 뒤에 다시 쓰기 때문입니다. 내용을 확실히 없애려면 원본 데이터로 [인덱스를 다시 구축](#복구와-인덱스-재구축)하고 기존 인덱스를 삭제하세요. 보존 정책에는 백업도 포함하세요. Lance 파일을 직접 삭제하면 사용 중인 테이블이 손상될 수 있습니다.

### 인덱스 형식

인덱스는 생성할 때의 형식을 유지합니다. [`GET /indexes/{index}/stats`](api.ko.md#인덱스-목록-통계-삭제)의 `format`에서 확인할 수 있습니다.

| 형식 | 필터와 정렬 | 전각 문자와 숫자 |
| --- | --- | --- |
| 1, 이전 버전에서 만든 모든 인덱스 | 정수만 지원 | 전각으로 입력한 검색어만 일치 |
| 2, 새로 만드는 모든 인덱스 | 정수와 소수 지원 | `ＡＰＩ`와 `API`처럼 일반 표기와 일치 |

형식 1 인덱스는 계속 읽고 쓸 수 있으며 바로 이전 버전의 서버에서도 사용할 수 있습니다. 형식 2로 바꾸려면 [인덱스를 다시 구축](#복구와-인덱스-재구축)하세요. **새 인덱스를 만들기 전에 모든 서버를 업그레이드하세요.** 이전 버전은 형식 2를 알지 못하므로 이 형식의 인덱스를 사용하면 안 됩니다.

### 이전 버전에서 업그레이드하기

1. 모든 서버를 교체합니다. 배포하는 동안 새 서버와 이전 서버가 기존 인덱스를 함께 사용할 수 있습니다. 검색 결과 캐시는 서로 공유하지 않습니다.
2. 기존 인덱스마다 `optimize`를 한 번 실행합니다. 필터를 빠르게 하는 색인이 만들어집니다. 전문 검색 색인도 다시 만듭니다. 이전 버전은 40바이트 이상, 한글로 약 14자 이상인 단어를 색인하지 않았기 때문입니다. 그전까지는 `stats`에 `outdated`로 표시됩니다. 그 뒤에는 이전 버전 서버에서 `optimize`를 실행하지 마세요. 결과는 같지만 필터용 색인을 갱신하는 속도가 훨씬 느립니다.
3. 오류 문구를 해석하는 클라이언트를 확인합니다. 이제 모든 오류에 `code`가 있습니다. 본문 크기를 초과하면 HTTP 400 대신 413을 반환하고 검색 본문은 1 MiB로 제한합니다.
4. 다중 검색 요청을 확인합니다. 이전 버전에서 무시하던 알 수 없는 옵션을 이제 거부합니다.

### 이전 버전의 테이블 업그레이드

1. 이전 버전 서버에서 새 쓰기를 중단하고 진행 중이던 쓰기가 끝날 때까지 기다립니다. 업그레이드에 앞서 일관성 있는 백업을 확보하세요.
2. 새 버전을 시작합니다. 첫 문서 변경이나 비어 있지 않은 인덱스의 `optimize`가 내부 문서 키 선언을 확인합니다. 선언이 없으면 삭제 기록까지 포함해 ID를 읽고 중복이 없는지 확인한 뒤 키를 등록합니다. ID 집합 크기에 비례해 일시적으로 메모리가 필요합니다.
3. 중복 ID나 호환되지 않는 키로 HTTP 409가 반환되면 원래 테이블을 보존하고 원본 데이터로 다시 구축합니다. 서비스 재개 전 대표 검색어와 버전별 문서 갱신을 확인하세요.

### 복구와 인덱스 재구축

인덱스 정의는 생성 후 고정됩니다. 스키마, 토크나이저나 공개 범위를 바꾸려면 새 이름으로 인덱스를 만들고 애플리케이션에서 전환 시점을 계획하세요.

1. `GET /indexes/{index}`로 기존 정의를 보관합니다. 쓰기를 중단하거나 일관성 있는 원본 스냅샷과 그 시점의 변경 스트림 위치를 기록합니다.
2. 요청당 1,000건과 8 MiB 한도 안에서 새 인덱스에 문서를 나눠 적재합니다. 뒤늦게 도착하는 이벤트가 삭제한 문서를 복원하지 않도록 버전을 유지하고 삭제 이벤트도 다시 반영합니다.
3. 최신 변경분까지 반영한 뒤 `optimize`를 실행합니다. 관리자와 범위를 제한한 검색 키로 각각 문서 수와 대표 검색 결과를 비교합니다. 비공개 문서와 삭제 문서도 따로 확인하세요.
4. 모든 서버의 검색 키와 쓰기 키 허용 목록을 갱신하고 읽기와 쓰기를 함께 전환합니다. 롤백이 필요할 수 있는 동안에는 기존 인덱스를 보관하세요. 기존 인덱스로 되돌릴 때는 그동안의 변경분을 먼저 반영합니다.

저장소 전체를 백업하려면 모든 쓰기와 관리 작업을 일시 중단하고 데이터베이스 디렉터리나 전용 경로 전체의 스냅샷을 만듭니다. 별도 위치에 복원해 검증한 뒤 `TEXTQ_URI`를 바꾸세요. 키와 모델 설정은 별도로 보관합니다.

## 상태 확인과 문제 해결

프로세스가 응답하면 `GET /health`가 `{"status":"ok"}`를 반환합니다. 프로세스가 살아 있는지 확인할 때 사용하세요. `GET /ready`는 저장소가 응답하지 않거나 버킷이나 데이터 디렉터리가 없는 동안 HTTP 503을 반환합니다. 인스턴스로 트래픽을 보낼지 판단하는 데 사용하고 이 결과로 서버를 재시작하지는 마세요. 두 경로 모두 키가 필요 없습니다. 인덱스와 접근 권한까지 확인하려면 범위를 제한한 검색 키로 결과를 알고 있는 문서를 검색하세요.

### 지표와 로그

`GET /metrics`는 프로세스 하나의 지표를 Prometheus 텍스트 형식으로 반환합니다. 관리자 키가 필요합니다. 모든 인스턴스에서 각각 수집하세요.

| 지표 | 의미 |
| --- | --- |
| `textq_request_duration_seconds` | `method`, `route`, `status`별 처리 시간 히스토그램입니다. `_count` 값이 요청 수입니다. |
| `textq_result_pages_total` | `cache`별 결과 페이지 수입니다. 값은 `memory`, `redis`, `miss`, `bypass` 중 하나입니다. |
| `textq_file_reads_total` | 객체 저장소의 인덱스 파일을 읽은 횟수입니다. `source`가 `memory`면 [파일 캐시](#파일-캐시), `storage`면 저장소에서 읽었습니다. |
| `textq_automatic_optimizations_total` | `outcome`별 백그라운드 [최적화](#인덱스-최적화) 횟수입니다. 값은 `ok` 또는 `failed`입니다. |
| `textq_automatic_prunes_total` | `outcome`별 백그라운드 [이전 버전 제거](#이전-버전-제거) 횟수입니다. 값은 `ok` 또는 `failed`입니다. |
| `textq_optimization_tasks_total` | `outcome`별 [Cloud Tasks](#cloud-tasks로-최적화-시작하기) 요청 횟수입니다. 값은 `ok` 또는 `failed`입니다. |
| `textq_active_requests` | `lane`별로 처리 중인 요청 수입니다. 여러 질의를 한 번에 보낸 요청은 실행 중인 질의마다 따로 셉니다. `reader`는 검색 키, `trusted`는 쓰기 키와 관리자 키, `optimizer`는 최적화 키입니다. 각각 [별도의 슬롯](api.ko.md#동시-처리와-시간-제한)을 사용합니다. |

지표와 요청 로그에는 `/indexes/{index}/search` 같은 경로 형식만 기록합니다. 인덱스 이름, 문서 ID, 검색어와 키는 포함하지 않습니다. 응답을 받기 전에 클라이언트 연결이 끊긴 요청은 상태 `499`로 집계합니다. 이때도 서버는 쓰기를 끝까지 마칩니다. 상태 코드가 500 이상인 요청은 경고로 기록합니다. 모든 요청을 기록하려면 `RUST_LOG=lancedb_textq=debug`를 설정하세요.

| 증상 | 조치 |
| --- | --- |
| 시작 실패 | 키 길이와 중복 여부, 검색 키와 쓰기 키 JSON, `PORT`를 확인합니다. `docker compose logs --tail 50 textq`로 로컬 로그를 확인하고 공유 전에 민감한 정보를 제거합니다. |
| HTTP 401 또는 403 | 인증 키와 허용된 인덱스 이름, 관리자 전용 작업인지 확인합니다. |
| 로그의 `cannot queue an optimization` | `access token`은 메타데이터 서버에서 토큰을 받지 못한 경우입니다. `Cloud Tasks: HTTP 403`이면 역할을, `HTTP 404`이면 큐 이름을 확인합니다. |
| 재시작 후 HTTP 404 | 새로 생성하기 전에 URI, 작업 디렉터리와 Compose 프로젝트 이름을 확인합니다. |
| 인덱스 생성 시 HTTP 409 | 다른 요청이 성공했을 수 있습니다. 기존 정의를 읽어 의도한 스키마와 일치하는지 확인합니다. |
| 쓰기 시 HTTP 501 | 조건부 생성을 지원하는 저장소를 사용합니다. 여러 클라이언트가 동시에 요청할 때의 동작도 확인합니다. |
| HTTP 503 | 응답의 [`code`](api.ko.md#오류와-재시도)를 확인합니다. `server_misconfigured`라면 서버 로그에서 `ko-dic` 파일 누락, 인덱스와 맞지 않는 검색 프로필, 요청을 거부하는 임베딩 서버가 있는지 확인합니다. 그 외에는 최초 색인 생성을 마치거나 동시 요청 수를 줄입니다. 일시적인 오류라면 `Retry-After`에 따라 기다린 뒤 재시도합니다. 재시도 횟수를 제한하고 간격은 점차 늘리세요. |
| HTTP 500 | 서버 로그, 저장소 권한과 남은 공간을 확인합니다. 데이터가 커밋됐는지 확인한 뒤 같은 버전으로 재시도합니다. |
| 저장 공간이 계속 증가 | 변경할 때마다 이전 버전이 기본 7일 동안 남습니다. [이전 버전을 더 일찍 제거](#이전-버전-제거)하세요. |
| 소수 값이 거부됨 | [형식 1](#인덱스-형식) 인덱스입니다. |
| 검색 지연 | 일치하는 문서가 많은 검색어와 큰 오프셋, 저장소 왕복 시간을 측정합니다. 한 페이지에 적은 수의 문서만 반환해도 정확한 총건수를 계산하려면 일치하는 행의 ID를 처리해야 합니다. |

각 프로세스는 검색 키 요청 16개와 쓰기 키 및 관리자 키 요청 16개를 동시에 처리합니다. 이를 초과한 요청은 0.5초를 기다린 뒤 HTTP 503을 받습니다. 한 번의 검색은 하나의 테이블 스냅샷을 사용하며 다음 페이지를 요청할 때는 새 커밋이 반영될 수 있습니다.
