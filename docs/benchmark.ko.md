# TextQ 벤치마크

[홈](../README.ko.md) · [English](benchmark.md) · **한국어**

측정 목적에 맞게 테스트를 선택하세요.

| 측정 목적 | 테스트 | 준비물 |
| --- | --- | --- |
| 내 장비에서 검색이 얼마나 빠른가요? | [로컬 볼륨](#로컬-볼륨) | 실행 중인 TextQ 서버 한 대 |
| 여러 서버에서 동시에 써도 결과가 같나요? 저장소에는 몇 번 접근하나요? | [로컬 서버 4대](#로컬-서버-4대) | Docker와 Compose |
| 원하는 리전에서 이 부하를 처리하는 비용은 얼마인가요? | [Cloud Run과 GCS](#cloud-run과-gcs) | 측정 전용 서비스와 버킷, Google Cloud CLI |

저장소 루트에서 명령을 실행하세요. [`benchmark.py`](../scripts/benchmark.py)는 HTTP 요청을 보내고 [`cloud_usage.py`](../scripts/cloud_usage.py)는 같은 시간대의 Cloud Monitoring 지표를 읽습니다. 두 스크립트는 Python 3.10 이상의 표준 라이브러리로 동작합니다. **`--execute`를 생략하면 두 스크립트 모두 네트워크 요청이나 인증 정보 조회 없이 JSON 실행 계획을 출력합니다.** 클라우드 리소스는 직접 준비하고 정리해야 합니다.

## 캐시 설정별 비교

로컬 응답 시간과 서버 4대의 비용 예시는 [검색 결과 캐시](operations.ko.md#검색-결과-캐시)를 끄고 측정한 값입니다. 같은 조건으로 측정하려면 실행 전에 **모든 TextQ 서버**에 `TEXTQ_CACHE_MEMORY_MIB=0`을 설정하고 `TEXTQ_REDIS_URL`은 지정하지 마세요. 서버 4대 테스트는 이 구성이 기본입니다. 일반 Compose 서비스에서는 메모리 캐시가 기본으로 켜져 있습니다.

같은 인덱스에 메모리 캐시만 사용한 경우와 공유 Redis나 Valkey를 추가한 경우로 나누어 `--search-only`를 반복하세요. 설정을 바꿀 때마다 서버를 재시작합니다. Redis 효과만 측정하려면 URL은 유지하고 `TEXTQ_CACHE_MEMORY_MIB=0`으로 설정하세요. `cacheStatuses`를 `warmMs` 및 저장소 작업 횟수와 함께 비교합니다. 이 테스트는 여섯 검색어를 자주 반복하므로 운영 환경의 적중률은 실제 읽기 권한, 검색어와 쓰기 빈도를 반영해 따로 측정하세요. 캐시에 적중해도 최신 테이블 버전을 조회하며 `cloud_usage.py`는 Redis 비용을 포함하지 않습니다.

## 로컬 볼륨

[Docker Compose](../README.ko.md)로 테스트 서버를 시작하고 클라이언트를 실행할 셸에 서버와 같은 `TEXTQ_MASTER_KEY`를 환경 변수로 내보내세요. 신뢰하는 HTTPS 주소나 루프백 HTTP 주소를 사용하세요. 적재할 때마다 `bench_`로 시작하는 임의의 인덱스가 하나 남습니다. 이름이 충돌하면 문서를 보내기 전에 중단합니다. 전용 테스트 볼륨이나 버킷을 사용하세요.

```sh
umask 077
REPORTS=$(mktemp -d "${TMPDIR:-/tmp}/textq.XXXXXXXX")
printf 'Reports in %s\n' "$REPORTS"
python3 scripts/benchmark.py --url http://127.0.0.1:8080
python3 scripts/benchmark.py --url http://127.0.0.1:8080 \
  --documents 32000 --writers 4 --iterations 21 --execute > "${REPORTS:?}/local.json" &&
  cat "$REPORTS/local.json"
```

`status`가 `ok`이면 실제 실행 결과의 인덱스로 검색만 따로 측정합니다. 문서 수는 동일하게 유지하세요. `--search-only`는 `bench_` 뒤에 소문자 16진수 24자리가 붙는 인덱스 이름을 받으며 상태 확인과 검색만 요청합니다.

```sh
INDEX=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["index"])' < "$REPORTS/local.json")
python3 scripts/benchmark.py --url http://127.0.0.1:8080 \
  --search-only "$INDEX" --documents 32000 --iterations 100 --execute
```

### 측정 예시

릴리스 컨테이너 한 개를 CPU 2개와 메모리 4 GiB로 제한하고 로컬 Docker 볼륨에 합성 문서 32,000건을 저장했습니다. 쓰기 요청 네 개를 병렬로 보냈을 때 동시 쓰기 검증을 포함한 적재는 **3.49초**, 이후 최적화는 **1.71초** 걸렸습니다.

| 검색어 | 일치 건수 | 중앙값 | p95 |
| --- | ---: | ---: | ---: |
| `트리` | 8,000 | 21.62 ms | 29.22 ms |
| `ㄱㄹㅍ` | 8,000 | 28.72 ms | 37.04 ms |
| `최단경로` | 4,000 | 23.20 ms | 30.27 ms |
| `C++` | 4,000 | 20.79 ms | 30.27 ms |
| `shortest route` | 10,667 | 24.33 ms | 31.54 ms |
| `27128` | 1 | 12.42 ms | 18.91 ms |

한 클라이언트에서 예열 후 검색어마다 100회씩 순차적으로 조회했습니다. 측정한 600회의 평균 처리량은 **초당 44.39회**였습니다. 같은 호스트의 HTTP 왕복 시간이 포함됩니다. 호스트 부하와 문서 분포에 따라 결과가 달라집니다. Cloud Run 인스턴스 시작과 GCS 통신 시간은 포함되지 않습니다.

## 클라이언트 검증 항목

1. 각 쓰기 스레드가 같은 ID에 서로 다른 버전을 쓰면서 별도의 문서도 하나씩 저장합니다. 가장 높은 버전이 남는지 확인한 뒤 해당 ID를 삭제하고 이전 버전의 갱신을 다시 보냅니다. 삭제한 문서가 다시 나타나면 실패합니다.
2. 나머지 문서를 최대 1,000건씩 나눠 적재한 뒤 `optimize`를 실행합니다. 기본값은 문서 32,000건, 쓰기 스레드 4개입니다. `--documents`는 8건부터 100,000건까지, `--writers`는 문서 수를 넘지 않는 범위에서 2개부터 16개까지 지정할 수 있습니다.
3. 빈 질의로 전체 건수를 확인합니다. 한글 부분 문자열, 초성, 띄어쓰기, 기호, 영문 BM25와 번호를 여섯 검색어로 측정합니다. 오타 보정을 끄고 최대 20건을 요청한 뒤 전체 건수, 페이지 크기, ID 중복 여부를 확인합니다. 본문에는 `simple` 토크나이저를 사용합니다. 한국어 형태소 검색은 실제 문서와 사전으로 별도 측정하세요.

`--iterations`로 검색어별 측정 횟수를 1~100회로 지정합니다. `searchRequests`에는 빈 질의, 검색어별 예열 1회와 전체 측정 횟수가 들어갑니다. 기본값 21회이면 `1 + 6 × (1 + 21) = 133`건, 100회이면 607건입니다. 검색 전용 실행에는 상태 확인 요청이 한 번 더 있습니다. 적재 중 검증 요청은 별도입니다.

| 결과 필드 | 의미 |
| --- | --- |
| `probeWriterProcesses` | 동시에 보낸 첫 문서 배치에 응답한 프로세스 수입니다. `--require-multiple-instances`는 2개 이상일 때만 통과합니다. |
| `firstHealthMs` | 첫 상태 확인 왕복 시간입니다. 이미 실행 중인 인스턴스일 수 있습니다. |
| `firstSearchMs` | 검색 측정 단계의 첫 번째 빈 질의 처리 시간입니다. |
| `bulkDocumentsPerSecond` | 동시 쓰기와 삭제 검증을 제외한 적재 속도입니다. |
| `ingestIncludingProbeMs`, `optimizeMs` | 검증을 포함한 전체 적재와 이후 최적화에 각각 걸린 시간입니다. |
| `warmMs`, `warmReadsPerSecond` | 검색어별 중앙값과 p95, 순차 검색 처리량입니다. 요청마다 새 연결을 사용하므로 네트워크와 HTTPS의 TLS 처리 시간이 포함됩니다. |
| `requests`, `statuses` | 상태 확인을 포함한 모든 단계의 총 요청 수와 상태별 건수입니다. |
| `cacheStatuses` | 적재 중 검증과 예열을 포함한 모든 검색 응답의 `x-textq-cache` 값별 건수입니다. 헤더가 없으면 `unknown`으로 집계합니다. |

## 로컬 서버 4대

[Compose 테스트](../tests/gcs.compose.yaml)는 TextQ 서버 4대와 GCS 에뮬레이터, [측정 클라이언트](../tests/gcs_cluster.py)를 실행합니다. Google Cloud 계정은 필요 없습니다. 처음 이미지를 내려받고 TextQ를 빌드할 때 인터넷이 필요합니다. 실행 중에는 외부 네트워크와 호스트 포트를 사용하지 않습니다.

```sh
(
  set -eu
  project="textq-check-$$"
  export TEXTQ_TEST_IMAGE="lancedb-textq:local"
  docker build -t "$TEXTQ_TEST_IMAGE" .
  cluster_test() {
    docker compose -p "$project" -f tests/gcs.compose.yaml "$@"
  }
  trap 'cluster_test down --volumes' EXIT
  cluster_test up --no-build --abort-on-container-exit --exit-code-from probe
)
```

첫 배치가 서로 다른 프로세스 4개에 도달해야 합니다. 적재와 최적화 후 클라이언트는 서버 4대에 번갈아 요청을 보내며 `readOnly` 단계를 실행합니다. 성공하면 `All four instances agree on the document count.`가 표시됩니다. 셸은 종료 시 테스트 컨테이너와 볼륨을 정리합니다.

로컬 프록시가 XML API 요청을 종류별로 세어 `emulator.classA`와 `emulator.classB`에 기록합니다. `emulator.responseBodyBytes`는 저장소에서 TextQ로 보낸 응답 본문의 바이트 수입니다. 프록시를 거치는 시간이 추가되므로 실제 클라우드 성능은 별도로 측정하세요.

### 저장소 작업비 계산 예시

릴리스 컨테이너 4개와 같은 합성 문서로 세 번 실행하고 `readOnly` 단계만 집계했습니다. 단일 리전 Standard 버킷과 평면 네임스페이스의 [GCS 단가](https://cloud.google.com/storage/pricing)를 적용했습니다. Class A는 1,000회당 0.005달러, Class B는 0.0004달러입니다. 객체 목록 조회는 Class A에, 객체 읽기와 범위 읽기는 Class B에 해당합니다.

| 실행 | 검색 수 | Class A | Class B | 검색 100만 회당 GCS 작업비 추정 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 133 | 133 | 1,202 | $8.62 |
| 2 | 133 | 133 | 1,249 | $8.76 |
| 3 | 133 | 133 | 1,204 | $8.62 |

검색 100만 회당 작업비는 `(Class A 횟수 × 5 + Class B 횟수 × 0.4) / 검색 수`로 환산했습니다. 검색마다 최신 테이블 버전을 확인하는 목록 조회가 한 번씩 발생해 이 조회만으로 검색 100만 회당 5달러입니다. 색인의 파일 배치와 캐시 상태에 따라 읽기 횟수가 달라집니다. 저장소에서 TextQ로 보낸 응답 본문은 검색 한 번당 평균 약 537 KiB였습니다. 이 추정에는 Cloud Run과 데이터 보관·전송 비용이 포함되지 않습니다.

### 캐시 적중 시 저장소 요청 수

별도 에뮬레이터 실험에서 세 개의 로컬 TextQ 프로세스가 동일한 합성 문서 32,000건의 최적화된 인덱스를 열었습니다. 각각 캐시 끄기, Redis만 사용, 두 캐시 모두 사용으로 설정했습니다. 여섯 질의를 미리 실행하고 저장소 카운터를 초기화한 뒤, 프로세스마다 각 질의를 두 번씩 실행했습니다. 결과에 포함된 문서와 순서가 모두 일치했습니다.

| 결과 출처 | 검색 수 | 목록 조회 | 객체 읽기 | 저장소 응답 바이트 |
| --- | ---: | ---: | ---: | ---: |
| LanceDB, 캐시 끄기 | 12 | 12 | 110 | 6,574,928 |
| Redis 적중 | 12 | 12 | 0 | 192,720 |
| 메모리 적중 | 12 | 12 | 0 | 192,720 |

캐시를 켠 두 프로세스는 측정한 요청이 모두 캐시에 적중했습니다. 최신 버전 확인은 유지하면서 저장소 응답 바이트가 97.1% 줄었습니다. 위 단가로 GCS 작업비만 계산하면 검색 100만 회당 캐시를 끈 경우 약 8.67달러, 모두 적중한 경우 5달러입니다. 실제 절감액은 쓰기로 스냅샷이 변경되는 빈도와 검색 반복률에 따라 달라집니다. Redis와 연산 비용은 별도로 계산하세요.

## Cloud Run과 GCS

Google Cloud에서 실행하면 비용이 발생할 수 있습니다. 위 결과는 모두 로컬 측정값입니다. 테스트 서비스를 준비할 때는 [운영 가이드](operations.ko.md)를 참고하세요.

- 비공개 Cloud Run 서비스와 전용 Standard 버킷을 같은 리전에 준비합니다. 버킷에는 단일 리전과 평면 네임스페이스를 사용합니다. GCS는 이 지표를 버킷 단위로 집계하므로 경로 접두사가 달라도 공유 버킷에는 다른 요청이 섞입니다.
- `TEXTQ_URI=gs://<bucket>/textq`를 설정하고 서비스 ID에 버킷의 객체 조회, 목록, 생성, 삭제 권한을 부여합니다. 비밀 관리 도구로 측정 전용 관리자 키를 주입합니다. 운영 데이터와 키는 분리하세요.
- 비용 계산을 위해 요청 기반 과금을 사용하고 시작 CPU 부스트를 끕니다. 예시 설정은 2 vCPU, 메모리 4 GiB, 인스턴스 0~4개, 인스턴스당 동시 요청 1개입니다. 동시 요청 수를 낮추면 쓰기 요청이 여러 인스턴스에 분산되기 쉽습니다. 서비스 시간 제한은 부하에 맞추세요. 클라이언트의 소켓 시간 제한은 300초입니다.
- 서비스 호출과 프로젝트 지표 조회 권한이 있는 계정으로 `gcloud`에 로그인합니다. `--cloud-run`은 포트 443의 HTTPS `*.run.app` 주소에만 [Cloud Run ID 토큰](https://docs.cloud.google.com/run/docs/authenticating/service-to-service)을 `X-Serverless-Authorization` 헤더로 보냅니다. 인증이 필요한 요청에는 TextQ 관리자 키를 `Authorization` 헤더로 보냅니다. 리디렉션은 따라가지 않습니다.
- 측정 구간에 다른 요청, 배포 점검, 정리 작업이 섞이지 않도록 시작 전후 최소 2분씩 여유를 두세요. 두 테스트 사이에는 최소 3분 간격을 두세요.

### 적재와 검색

`URL`에는 측정 서비스의 HTTPS 원본 주소를 설정하고, 서버와 같은 `TEXTQ_MASTER_KEY`를 환경 변수로 내보내세요. 이후 명령은 같은 셸에서 실행하세요.

```sh
umask 077
REPORTS=$(mktemp -d "${TMPDIR:-/tmp}/textq.XXXXXXXX")
printf 'Reports in %s\n' "$REPORTS"
python3 scripts/benchmark.py --url "$URL" --cloud-run --require-multiple-instances
python3 scripts/benchmark.py --url "$URL" --cloud-run --require-multiple-instances \
  --execute > "${REPORTS:?}/cloud-load.json" &&
  cat "$REPORTS/cloud-load.json"
```

### 검색 전용 측정

적재가 성공한 뒤 최소 3분을 기다리세요. `--require-multiple-instances`를 빼고 같은 인덱스에 질의하면 적재와 최적화를 제외한 검색만 측정할 수 있습니다.

```sh
INDEX=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["index"])' < "$REPORTS/cloud-load.json")
python3 scripts/benchmark.py --url "$URL" --cloud-run --search-only "$INDEX" \
  --documents 32000 --iterations 100 --execute > "${REPORTS:?}/cloud-reads.json" &&
  cat "$REPORTS/cloud-reads.json"
```

### 사용량과 비용 계산

`PROJECT`, `REGION`, `SERVICE`, `BUCKET`에 각각 프로젝트 ID, 리전, 서비스 이름, `gs://`를 제외한 버킷 이름을 넣으세요. 예시는 검색 전용 보고서를 사용합니다. 전체 부하는 `REPORT="${REPORTS:?}/cloud-load.json"`으로 바꿔 이 단계를 반복하세요. `--cloud-run`으로 실행해 성공한 보고서만 사용할 수 있습니다.

```sh
REPORT="${REPORTS:?}/cloud-reads.json"
python3 scripts/cloud_usage.py --report "$REPORT" \
  --project "$PROJECT" --region "$REGION" --service "$SERVICE" --bucket "$BUCKET"
```

실행 계획의 `window.readyAfter`는 UTC 기준 조회 가능 시각입니다. 스크립트는 측정 전후 1분씩을 조회 구간에 더합니다. [Cloud Monitoring 지표](https://docs.cloud.google.com/monitoring/api/metrics_gcp_p_z)의 60초 표본 간격과 GCS 지표 게시 지연 최대 210초를 고려해 측정이 끝난 뒤 최소 270초가 지나면 `--execute`로 조회할 수 있습니다.

사용량만 보려면 위 명령에 `--execute`만 추가하세요. 비용까지 추정하려면 [Cloud Run 가격표](https://cloud.google.com/run/pricing)와 [Cloud Storage 가격표](https://cloud.google.com/storage/pricing)에서 해당 리전의 USD 정가를 확인하고 아래 순서로 셸 변수 다섯 개를 설정하세요.

| 변수 | 가격 단위 |
| --- | --- |
| `CPU` | 활성 vCPU·초당 |
| `MEMORY` | 활성 GiB·초당 |
| `REQUESTS` | Cloud Run 요청 100만 회당 |
| `CLASS_A` | GCS Class A 작업 1,000회당 |
| `CLASS_B` | GCS Class B 작업 1,000회당 |

```sh
python3 scripts/cloud_usage.py --report "$REPORT" \
  --project "$PROJECT" --region "$REGION" --service "$SERVICE" --bucket "$BUCKET" \
  --vcpus 2 --gib 4 --rates "$CPU" "$MEMORY" "$REQUESTS" "$CLASS_A" "$CLASS_B" \
  --execute > "${REPORT:?}.usage.json" &&
  cat "$REPORT.usage.json"
```

`--vcpus`와 `--gib`는 실제 인스턴스에 맞추세요. 과금 대상 인스턴스 시간에 CPU와 메모리 할당량 및 단가를 곱한 뒤 요청과 저장소 작업 비용을 더합니다. `estimatedUSD.subtotal`은 측정 구간의 정가 기준 추정액입니다. 검색 전용 보고서에만 `estimatedUSD.perMillionSearches`가 표시됩니다. 예열과 상태 확인 한 번을 포함한 전체 구간의 비용을 검색 횟수에 비례해 100만 회로 환산합니다.

### 결과를 비교하기 전에 확인할 사항

- 종료 코드가 0이 아니면 측정에 실패한 것입니다. 부하 테스트 보고서의 `error`와 `statuses`를 확인하세요. 동시 쓰기를 처리한 프로세스가 하나뿐이면 인스턴스 수 제한과 동시 요청 설정을 확인하세요.
- 과금 시간이나 저장소 작업 표본이 없거나, 서버와 측정 클라이언트의 요청 수가 다르거나, 미분류 작업이 있으면 가격을 추정하지 않습니다. 조회 구간과 `usage.gcsByMethodAndStatus`를 확인하세요. `usage.peakSampledInstances`에는 1분 간격의 표본 사이에 생겼다 사라진 인스턴스가 빠질 수 있습니다.
- 동시 요청 수, 캐시 상태와 인스턴스 시작 빈도가 비슷한 조건에서 비교하세요. 운영 환경의 쓰기 빈도와 검색량은 구분해 추정하세요. 저장 용량, 데이터 전송, 빌드, 레지스트리, 로깅, 세금, 할인과 무료 구간은 별도입니다. 실제 비용은 최종 청구 내역에서 확인하세요.

사용량을 확인한 뒤 필요한 보고서만 보관하고 측정 전용 리소스를 정리하세요. 버킷의 소프트 삭제와 이전 버전 보존 설정도 확인하세요. 보고서에는 서비스 주소와 리소스 이름이 들어 있으므로 비공개로 보관하세요.
