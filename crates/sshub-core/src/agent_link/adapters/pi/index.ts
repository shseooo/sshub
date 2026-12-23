// sshub 에이전트 연계 — pi 확장.
import { connect } from "../link.ts";

export default function (pi: any) {
  let link: ReturnType<typeof connect> | undefined;
  pi.on("session_start", (_event: any, ctx: any) => {
    link?.close();
    link = connect("pi", (text) => pi.sendUserMessage(text, { deliverAs: "followUp" }));
    link?.state(ctx.isIdle() ? "idle" : "busy");
  });
  pi.on("input", (event: any) => {
    if (event.source === "interactive") link?.prompt(event.text);
  });
  pi.on("agent_start", () => link?.state("busy"));
  // agent_end 뒤에는 자동 재시도·압축이 이어질 수 있어 settled를 본다.
  pi.on("agent_settled", (event: any) => link?.state(event.aborted ? "interrupted" : "idle"));
  pi.on("session_shutdown", () => {
    link?.close();
    link = undefined;
  });
}
