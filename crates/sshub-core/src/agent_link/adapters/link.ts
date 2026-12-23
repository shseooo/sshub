// sshub 에이전트 연계 — pi와 opencode가 함께 쓰는 연결. 프로토콜은 docs/DESIGN-agent-link.md §6.
import net from "node:net";

type State = "starting" | "idle" | "busy" | "interrupted" | "offline";

/** sshub가 띄운 pane이 아니면 `undefined`. */
export function connect(agent: "pi" | "opencode", onMessage: (text: string) => void) {
  const sock = process.env.SSHUB_AGENT_SOCK;
  const token = process.env.SSHUB_AGENT_TOKEN;
  if (!sock || !token) return;

  const socket = net.connect(sock);
  // 이 연결 때문에 에이전트가 끝나지 못하면 안 된다.
  socket.unref();
  socket.setEncoding("utf8");
  // 연계가 끊겨도 에이전트는 그대로 쓸 수 있어야 한다. 오류 뒤에는 close가 온다.
  socket.on("error", () => {});

  // 응답은 요청한 순서대로 온다. deliver·released는 요청 없이 온다.
  const waiting: ((ok: boolean) => void)[] = [];
  const request = (op: object, done: (ok: boolean) => void = () => {}) => {
    if (socket.destroyed || socket.writableEnded) return;
    waiting.push(done);
    socket.write(JSON.stringify({ v: 1, token, ...op }) + "\n");
  };

  let buffer = "";
  socket.on("data", (chunk: string) => {
    buffer += chunk;
    for (let end = buffer.indexOf("\n"); end >= 0; end = buffer.indexOf("\n")) {
      const message = JSON.parse(buffer.slice(0, end));
      buffer = buffer.slice(end + 1);
      if (message.op === "deliver") {
        // 중계기가 확인해 준 뒤에만 넣는다. 그 사이 사용자가 입력했거나 Esc를
        // 눌렀으면 메시지는 이미 대기열로 돌아가 있다.
        request({ op: "ack", id: message.id }, (ok) => ok && onMessage(message.text));
      } else if (message.op === "released") {
        socket.end();
      } else {
        waiting.shift()?.(message.op !== "error");
      }
    }
  });

  request({ op: "listen", agent });
  return {
    state: (state: State) => request({ op: "state", state }),
    /** 사용자가 친 말. 한 줄 한도를 넘기면 연결이 끊기므로 잘라 보낸다. */
    prompt: (text: string) => request({ op: "prompt", text: text.slice(0, 8000) }),
    close: () => {
      request({ op: "state", state: "offline" });
      socket.end();
    },
  };
}
