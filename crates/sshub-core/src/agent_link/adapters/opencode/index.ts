// sshub 에이전트 연계 — opencode V2 서버 플러그인. pane마다 전용 서버로 띄운다(launch).
import { connect } from "../link.ts";

// opencode는 작업 위치마다 플러그인을 따로 초기화할 수 있다. 이벤트는 서버 전체의
// 것이 오므로 하나만 접속한다. 둘이 붙으면 서로의 연결을 밀어낸다.
const CLAIMED = Symbol.for("sshub.link");

export default {
  id: "sshub.link",
  setup(ctx: any) {
    const shared = globalThis as any;
    if (shared[CLAIMED]) return;

    // 메시지를 받을 세션: 사용자가 마지막으로 입력한 최상위 세션. 세션은 첫 입력
    // 때 만들어지므로 그 전에는 받을 곳이 없다.
    let target: string | undefined;
    const running = new Set<string>();
    const child = new Map<string, boolean>();

    const lost = () => {
      target = undefined;
      link!.state("starting");
    };
    const link = connect("opencode", (text) => {
      Promise.resolve(ctx.session.prompt({ sessionID: target, text, delivery: "queue" })).catch(lost);
    });
    if (!link) return;
    shared[CLAIMED] = true;
    link.state("starting");

    const isChild = async (id: string) => {
      if (!child.has(id)) child.set(id, !!(await ctx.session.get({ sessionID: id })).parentID);
      return child.get(id);
    };
    const handle = async (type: string, data: any) => {
      const id: string = data.sessionID;
      switch (type) {
        case "session.created":
          child.set(id, !!data.parentID);
          break;
        case "session.deleted":
          if (id === target) lost();
          break;
        case "session.inbox.enqueued":
          // 하위 에이전트에게 준 일도 "user"로 온다.
          if (data.item.type === "user" && !(await isChild(id))) {
            target = id;
            // 우리가 넣은 메시지도 여기로 온다. 중계기가 걸러 낸다.
            link.prompt(data.item.payload?.text ?? "");
          }
          break;
        case "session.execution.started":
          running.add(id);
          break;
        case "session.execution.succeeded":
        case "session.execution.failed":
        case "session.execution.interrupted":
          running.delete(id);
          break;
      }
      if (id !== target || !type.startsWith("session.execution.")) return;
      if (running.has(id)) link.state("busy");
      else link.state(data.reason === "user" ? "interrupted" : "idle");
    };

    const events = new AbortController();
    void (async () => {
      try {
        for await (const event of ctx.event.subscribe({ signal: events.signal })) {
          // 이벤트 하나를 못 읽었다고 나머지까지 놓치지 않는다.
          if (event.type.startsWith("session.")) await handle(event.type, event.data).catch(() => {});
        }
      } catch {
        // 정리하며 끊은 것이다. 다른 이유라도 상태를 모르게 됐으니 접속을 닫는다.
      }
      link.close();
    })();
    return () => {
      shared[CLAIMED] = false;
      events.abort();
      link.close();
    };
  },
};
