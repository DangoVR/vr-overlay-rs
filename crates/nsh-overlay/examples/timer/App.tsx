import { cleanup, mount, signal, Text, View } from "nsh";
import { Button } from "./src/ui/Button";

const duration = 5 * 60 * 1000;

function readout(ms: number) {
  const seconds = Math.ceil(ms / 1000);
  const minutes = Math.floor(seconds / 60);
  return `${String(minutes).padStart(2, "0")}:${String(seconds % 60).padStart(2, "0")}`;
}

function App() {
  const remaining = signal(duration);
  const action = signal<"Start" | "Pause" | "Resume">("Start");
  let deadline = 0;
  let timer: number | undefined;
  cleanup(() => clearTimeout(timer));

  function tick() {
    const ms = Math.max(0, deadline - performance.now());
    remaining.set(ms);
    if (ms === 0) {
      action.set("Start");
      return;
    }
    timer = setTimeout(tick, Math.ceil(ms % 1000 || 1000));
  }

  function toggle() {
    if (action() === "Pause") {
      clearTimeout(timer);
      const ms = Math.max(0, deadline - performance.now());
      remaining.set(ms);
      action.set(ms > 0 ? "Resume" : "Start");
    } else {
      deadline = performance.now() + (remaining() || duration);
      action.set("Pause");
      tick();
    }
  }

  function reset() {
    clearTimeout(timer);
    remaining.set(duration);
    action.set("Start");
  }

  return (
    <View class="flex-1 bg-background px-[36px] pt-[28px]">
      <View class="h-[36px] items-center justify-center">
        <Text class="text-[24px] font-medium text-muted-foreground">
          {remaining() === 0 ? "Break over" : "Break timer"}
        </Text>
      </View>
      <View class="h-[140px] items-center justify-center">
        <Text class="text-[104px] font-semibold text-foreground" style={{ fontVariant: ["tabular-nums"] }}>
          {readout(remaining())}
        </Text>
      </View>
      <View class="mt-[12px] h-[80px] flex-row gap-[8px]">
        <Button label={action()} variant="primary" onPress={toggle} />
        <Button label="Reset" variant="secondary" onPress={reset} />
      </View>
    </View>
  );
}

mount(App);
