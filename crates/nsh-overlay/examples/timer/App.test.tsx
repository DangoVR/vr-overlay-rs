import { open, test } from "nsh/test";

test("pause preserves a partial second and a late tick ends the break", async () => {
  const app = await open("./App.tsx", { width: 600, height: 320, clock: {} });
  app.clock!.pause();
  await app.press("Start");
  await app.clock!.fastForward(1500);
  await app.press("Pause");
  await app.clock!.fastForward(5000);
  await app.waitFor("04:59");
  await app.press("Resume");
  await app.clock!.fastForward(600);
  await app.waitFor("04:58");
  await app.clock!.fastForward(300_000);
  await app.waitFor("00:00");
  await app.waitFor("Break over");
  await app.press("Start");
  await app.waitFor("05:00");
  await app.waitFor("Pause");
});

test("keyboard reset stops a running timer", async () => {
  const app = await open("./App.tsx", { platform: "web", width: 600, height: 320, clock: {} });
  app.clock!.pause();
  await app.keyboard.press("tab");
  await app.keyboard.press("enter");
  await app.waitFor("Pause");
  await app.clock!.fastForward(3000);
  await app.waitFor("04:57");
  await app.keyboard.press("tab");
  await app.keyboard.press("space");
  await app.clock!.fastForward(3000);
  await app.waitFor("05:00");
  await app.waitFor("Start");
});
