export function newWorkspace() {
  return {
    tasks: [
      { id:'login', name:'login-flaky', machine:'gpu-box', repo:'acme/web', step:4, status:'진행 중',
        detail:'로그인 테스트가 간헐적으로 실패하는 원인을 찾아 수정하고 PR을 엽니다.',
        steps:['코드와 규칙 읽기','실패 재현','원인 찾기','수정하고 테스트','증거 정리','PR 열기'],
        log:'$ pnpm test session -n 23\nrun 17/23 ........ ok\nrun 18/23 ........ FAIL\n  refresh token race at session.ts:88\n$ git diff --stat\n  session.ts       | 24 ++++++--\n  session.test.ts  | 14 +++++++' },
      { id:'payments', name:'payments-refactor', machine:'cloud-1', repo:'acme/payments', step:2, status:'답변 대기',
        detail:'서비스 중단 없이 결제 테이블을 이전합니다.',
        steps:['스키마 비교','이전 방식 결정','마이그레이션 작성','롤백 검증','배포 준비'],
        log:'$ pnpm db:diff\n+ payments.currency\n+ payments.amount_minor' },
      { id:'docs', name:'docs-migration', machine:'studio', repo:'acme/docs', step:5, status:'진행 중',
        detail:'이전 문서 경로를 유지하며 설치 가이드를 옮깁니다.',
        steps:['경로 수집','문서 변환','링크 갱신','리디렉션 설정','빌드 확인','변경점 정리'],
        log:'$ pnpm docs:build\n86 pages generated\n0 broken links' },
      { id:'release', name:'release-notes', machine:'laptop', repo:'acme/web', step:1, status:'보류',
        detail:'laptop이 깨어나면 릴리스 노트 작성을 이어갑니다.',
        steps:['변경점 모으기','버전 비교','초안 작성','검토'], log:'Waiting for laptop' }
    ],
    machines: [
      {name:'studio',status:'온라인',cpu:34,ram:18,total:36,detail:'Hub'},
      {name:'gpu-box',status:'작업 중',cpu:91,ram:52,total:64,detail:'login-flaky'},
      {name:'laptop',status:'잠자기',detail:'release-notes 보류 중'},
      {name:'cloud-1',status:'작업 중',cpu:4,ram:3,total:16,detail:'payments-refactor'},
      {name:'cloud-2',status:'오프라인',detail:'마지막 연결 2일 전'}
    ],
    messages:[
      {role:'me',text:'로그인 테스트가 가끔 깨져요. 공개 API는 그대로 두고 원인 찾아서 PR까지 부탁해요.'},
      {role:'agent',text:'23번 중 4번 실패를 재현했어요. 두 요청이 동시에 토큰을 갱신하는 게 원인이에요. gpu-box에서 수정하고 있어요.'},
      {role:'agent',text:'결제 테이블은 한 번에 바꾸면 이전 버전이 동작하지 않아요. 컬럼을 먼저 추가하고, 데이터 이전을 따로 진행하는 걸 추천해요.'}
    ],
    requests:[
      {id:'merge',type:'승인',repo:'acme/web',title:'PR #482 머지',detail:'login-flaky · 체크 14/14 통과'},
      {id:'question',type:'질문',repo:'acme/payments',title:'마이그레이션을 나눌까요?',detail:'payments-refactor · 추천안이 있어요'}
    ]
  }
}
