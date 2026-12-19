# Cloud Run과 GCS에서 측정하기

`scripts/benchmark.py`는 실제 HTTP 요청을 보내고, `scripts/cloud_usage.py`는 같은 시간대의 Google Cloud Monitoring 지표를 읽습니다. 두 스크립트는 Python 3.10 이상과 표준 라이브러리를 사용합니다. 기본 동작은 실행 계획 출력입니다. 클라우드 리소스를 만들거나 지우는 기능은 없습니다.

## 로컬에서 확인

이 예제는 [Docker Compose](../README.md)로 실행한 테스트 서버를 사용합니다. 서버와 같은 `TEXTQ_MASTER_KEY`를 환경 변수에 설정하세요.

```sh
umask 077
python3 scripts/benchmark.py --url http://127.0.0.1:8080
python3 scripts/benchmark.py --url http://127.0.0.1:8080 \
  --documents 32000 --writers 4 --iterations 21 --execute > /tmp/textq-local.json
```

기본 부하 테스트를 실행할 때마다 `bench_`로 시작하는 임의의 인덱스가 하나 남습니다. 전용 테스트 볼륨이나 버킷만 사용하세요. 이름이 충돌하면 기존 인덱스를 변경하지 않고 중단합니다.

### 로컬 볼륨에서 측정한 예

릴리스 컨테이너 한 개를 CPU 2개와 메모리 4 GiB로 제한하고 로컬 Docker 볼륨에 합성 문서 32,000건을 저장했습니다. 쓰기 요청 네 개를 병렬로 보냈을 때 동시 쓰기 검증을 포함한 적재는 3.49초, 이후 최적화는 1.71초 걸렸습니다.

```sh
INDEX=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["index"])' < /tmp/textq-local.json)
python3 scripts/benchmark.py --url http://127.0.0.1:8080 \
  --search-only "$INDEX" --documents 32000 --iterations 100 --execute
```

| 검색어 | 일치 건수 | 중앙값 | p95 |
| --- | ---: | ---: | ---: |
| `트리` | 8,000 | 21.62 ms | 29.22 ms |
| `ㄱㄹㅍ` | 8,000 | 28.72 ms | 37.04 ms |
| `최단경로` | 4,000 | 23.20 ms | 30.27 ms |
| `C++` | 4,000 | 20.79 ms | 30.27 ms |
| `shortest route` | 10,667 | 24.33 ms | 31.54 ms |
| `27128` | 1 | 12.42 ms | 18.91 ms |

한 클라이언트에서 예열 후 검색어마다 100회씩 순차적으로 조회한 결과입니다. 검색당 최대 20건을 반환했고, 600회 평균 처리량은 초당 44.39회였습니다. 같은 호스트의 HTTP 왕복 시간이 포함됩니다. 호스트 부하와 실제 문서 분포에 따라 수치가 달라지며, Cloud Run 인스턴스 시작과 GCS 통신 시간은 포함되지 않습니다.

## GCP 계정 없이 서버 4개로 재현하기

[격리된 Compose 테스트](../tests/gcs.compose.yaml)는 TextQ 네 개와 GCS 에뮬레이터, 측정 클라이언트를 실행합니다. 실행 중 외부 네트워크와 호스트 포트를 사용하지 않습니다. 처음 이미지들을 내려받고 TextQ를 빌드할 때는 인터넷이 필요합니다.

```sh
docker build -t lancedb-textq:local .
(
  set -eu
  project="textq-check-$$"
  cluster_test() {
    docker compose -p "$project" -f tests/gcs.compose.yaml "$@"
  }
  trap 'cluster_test down --volumes' EXIT
  cluster_test up --no-build --abort-on-container-exit --exit-code-from probe
)
```

첫 배치는 네 프로세스에 동시에 보냅니다. 같은 ID의 최신 버전과 삭제 이벤트를 확인한 다음 문서 32,000건을 적재하고 최적화합니다. 각 프로세스에서 검색한 총건수가 일치해야 통과합니다. `readOnly` 결과에서 `emulator.classA`와 `emulator.classB`는 로컬 XML API 요청을 종류별로 센 값입니다. `responseBodyBytes`는 저장소에서 서버로 전송한 응답 본문 크기입니다. 이 테스트는 요청을 세기 위한 로컬 프록시를 거치므로 지연 시간은 아래 클라우드 측정과 별도로 해석하세요.

### 저장소 작업비 계산 예

단일 리전 Standard 버킷과 평면 네임스페이스의 [Cloud Storage 단가](https://cloud.google.com/storage/pricing)를 예로 들면 Class A 작업은 1,000회당 0.005달러, Class B는 0.0004달러입니다. XML API에서 객체 목록 조회는 Class A에, 객체 읽기와 범위 읽기는 Class B에 해당합니다.

| 실행 | 검색 수 | Class A | Class B | 검색 100만 회당 GCS 작업비 추정 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 133 | 133 | 1,202 | $8.62 |
| 2 | 133 | 133 | 1,249 | $8.76 |
| 3 | 133 | 133 | 1,204 | $8.62 |

릴리스 서버 4개로 위 Compose 테스트를 세 번 실행하고, 각 실행의 `readOnly` 단계만 집계했습니다. 100만 회당 작업비는 `(Class A 횟수 × 5 + Class B 횟수 × 0.4) / 검색 수`로 환산했습니다. 검색마다 최신 테이블 버전을 확인하는 목록 조회가 한 번씩 발생했습니다. 이 조회만으로 검색 100만 회당 5달러입니다. 색인의 파일 배치와 캐시 상태에 따라 읽기 횟수가 달라질 수 있습니다.

저장소에서 TextQ로 보낸 응답 본문은 검색 한 번당 평균 약 537 KiB였습니다. 이 표에는 Cloud Run과 데이터 보관·전송 비용이 포함되지 않습니다. 실제 Cloud Run과 GCS 사용량은 아래 절차로 별도 측정하세요.

## 클라우드 측정 환경

- 측정 전용 비공개 Cloud Run 서비스와 같은 리전의 Standard 등급 GCS 버킷을 준비합니다. 버킷은 단일 리전, 평면 네임스페이스를 사용합니다. 전용 버킷을 써야 GCS 지표에 다른 서비스의 요청이 섞이지 않습니다. GCS 지표는 경로 접두사별로 나뉘지 않습니다.
- `TEXTQ_URI=gs://<bucket>/textq`를 지정합니다. 서비스 ID에 해당 버킷의 객체 조회, 목록, 생성, 삭제 권한을 부여합니다. 관리자 키는 Secret Manager 등으로 주입합니다. 실제 서비스 데이터와 키를 재사용하지 마세요.
- 예시 설정은 인스턴스당 2 vCPU, 메모리 4 GiB, 최소 0개, 최대 4개, 동시 요청 1개, 요청 기반 과금, 시작 CPU 부스트 해제입니다. 동시 요청 수를 낮추는 목적은 여러 인스턴스에서 같은 ID에 쓰는 상황을 재현하기 위함입니다. 요청 시간 제한은 부하에 맞춰 설정하세요. 측정 클라이언트의 소켓 타임아웃은 300초입니다.
- 실행자는 `gcloud`로 로그인하고 비공개 서비스 호출 및 프로젝트 모니터링 지표 조회 권한을 갖고 있어야 합니다. `--cloud-run`은 `https://*.run.app`에만 [Cloud Run ID 토큰](https://cloud.google.com/run/docs/authenticating/service-to-service)을 `X-Serverless-Authorization` 헤더로 보냅니다. TextQ의 관리자 키는 별도 `Authorization` 헤더로 전송합니다. 리디렉션을 따라가지 않습니다.
- 배포 시작과 종료, 사전 점검과 정리 작업의 사용량이 섞이지 않도록 측정 전후 최소 2분 동안 측정 대상에 다른 요청을 보내지 마세요. 사용량 확인이 끝난 뒤 측정용 리소스를 정리합니다. 버킷의 소프트 삭제와 이전 버전 보존 설정도 확인하세요.

## 지연 시간과 쓰기 검증

환경 변수 `URL`에 측정 서비스의 HTTPS 원본 주소를, `TEXTQ_MASTER_KEY`에 측정 전용 관리자 키를 설정합니다.

```sh
umask 077
python3 scripts/benchmark.py --url "$URL" --cloud-run --require-multiple-instances
python3 scripts/benchmark.py --url "$URL" --cloud-run --require-multiple-instances \
  --execute > /tmp/textq-benchmark.json
```

| 결과 필드 | 해석 |
| --- | --- |
| `probeWriterProcesses` | 동시에 보낸 첫 문서 배치들에 응답한 프로세스 수입니다. `--require-multiple-instances`는 이 값이 2 이상일 때만 통과합니다. |
| `firstHealthMs` | 첫 상태 확인의 왕복 시간입니다. 이미 실행 중인 인스턴스일 수 있습니다. |
| `firstSearchMs` | 검색 측정 단계에서 첫 번째 빈 질의를 처리한 시간입니다. |
| `bulkDocumentsPerSecond` | 최초 동시 쓰기와 삭제 검증을 제외한 적재 속도입니다. |
| `ingestIncludingProbeMs`, `optimizeMs` | 검증을 포함한 전체 적재와 최적화 소요 시간입니다. |
| `warmMs` | 최적화와 예열 후 여섯 검색어별 중앙값과 p95입니다. 각 요청마다 새 연결을 사용하므로 네트워크와 TLS 비용도 포함됩니다. |
| `warmReadsPerSecond` | 단일 클라이언트가 순차적으로 질의했을 때의 처리량입니다. |
| `requests`, `statuses` | 상태 확인, 쓰기, 최적화, 읽기 요청을 모두 합친 수와 HTTP 상태 분포입니다. |

동시 삽입에서 가장 높은 버전이 남는지, 삭제 직후 낮은 버전이 무시되는지, 전체 건수와 각 질의의 정확한 건수가 일치하는지 확인합니다. 기본 데이터는 합성 문서 32,000개입니다. 한글 제목, 초성, 띄어쓰기, 기호, 영문 BM25와 번호를 측정합니다. 본문은 `simple` 토크나이저를 사용합니다. 실제 한국어 형태소 검색 부하는 데이터와 사전에 따라 달라집니다.

### 검색만 반복하기

최초 적재와 최적화 비용을 제외하려면 위 테스트의 `index`와 동일한 문서 수를 사용합니다. Cloud Monitoring 표본이 겹치지 않게 이전 테스트가 끝나고 최소 3분 뒤 시작하세요.

```sh
INDEX=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["index"])' < /tmp/textq-benchmark.json)
python3 scripts/benchmark.py --url "$URL" --cloud-run --search-only "$INDEX" \
  --documents 32000 --iterations 100 --execute > /tmp/textq-reads.json
```

이 모드는 상태 확인과 검색만 요청합니다. 기본 인덱스 이름 형식과 문서 수가 맞아야 합니다. 아래 사용량 명령에서 `--report /tmp/textq-reads.json`을 지정하면 해당 구간의 비용을 따로 계산합니다.

## 사용량과 비용

`PROJECT`, `REGION`, `SERVICE`, `BUCKET`을 측정에 사용한 값으로 설정합니다. 버킷 이름에는 `gs://`를 붙이지 않습니다. `--execute`를 생략하면 네트워크 요청 없이 측정 구간과 지표를 읽을 수 있는 시각 `readyAfter`를 UTC로 출력합니다.

```sh
python3 scripts/cloud_usage.py --report /tmp/textq-benchmark.json \
  --project "$PROJECT" --region "$REGION" --service "$SERVICE" --bucket "$BUCKET"
```

[Cloud Monitoring 지표](https://docs.cloud.google.com/monitoring/api/metrics_gcp_p_z)를 1분 단위로 수집하기 때문에 벤치마크 전후에 1분씩 여유를 두고, GCS 지표 게시 지연까지 고려해 종료 후 270초가 지난 뒤 조회합니다. `--execute`만 추가하면 사용량을 확인할 수 있습니다. 비용 추정에는 [Cloud Run 가격표](https://cloud.google.com/run/pricing)와 [Cloud Storage 가격표](https://cloud.google.com/storage/pricing)에서 측정 리전의 USD 단가를 확인해 다음 순서로 지정합니다.

1. `CPU`는 활성 vCPU·초당 가격입니다.
2. `MEMORY`는 활성 GiB·초당 가격입니다.
3. `REQUESTS`는 Cloud Run 요청 100만 회당 가격입니다.
4. `CLASS_A`와 `CLASS_B`는 각각 GCS 작업 1,000회당 가격입니다.

```sh
python3 scripts/cloud_usage.py --report /tmp/textq-benchmark.json \
  --project "$PROJECT" --region "$REGION" --service "$SERVICE" --bucket "$BUCKET" \
  --vcpus 2 --gib 4 --rates "$CPU" "$MEMORY" "$REQUESTS" "$CLASS_A" "$CLASS_B" \
  --execute > /tmp/textq-usage.json
```

과금 대상 인스턴스 시간에 지정한 CPU와 메모리를 곱하고 요청 수와 GCS 작업별 사용량을 더합니다. `peakSampledInstances`는 분 단위 표본이므로 짧게 실행된 인스턴스가 빠질 수 있습니다. 메서드와 응답 코드별 원시 합계는 `gcsByMethodAndStatus`에 남습니다. 표본 누락, 벤치마크와 서버 요청 수 불일치, 미분류 작업이 있으면 가격 합계를 출력하지 않습니다.

`estimatedUSD.subtotal`은 **측정 구간의 정가 기준 추정액**입니다. 검색 전용 보고서에만 `estimatedUSD.perMillionSearches`를 제공합니다. 구간 내 상태 확인 한 번과 예열을 포함한 비용을 실제 검색 횟수에 비례해 100만 회로 환산합니다. 동시 요청 수, 캐시 상태, 인스턴스 시작 빈도가 달라지면 검색당 비용도 달라집니다.

데이터 보관, 네트워크 전송, 빌드, 레지스트리, 로깅, 세금, 할인과 무료 구간은 별도입니다. 운영 비용을 비교할 때는 실제 색인 갱신 빈도와 검색량을 구분하고 최종 청구 내역을 확인하세요.
