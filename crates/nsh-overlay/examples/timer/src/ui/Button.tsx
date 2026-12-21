import { Text, View } from "nsh";
import { Button as BaseButton } from "nsh/base";

interface ButtonProps {
  label: string;
  variant: "primary" | "secondary";
  onPress: () => void;
}

export function Button(props: ButtonProps) {
  return (
    <BaseButton
      class="group flex-1 rounded-[20px] p-[4px] focus-visible:bg-ring"
      accessibilityLabel={props.label}
      onPress={props.onPress}
    >
      <View
        class={`flex-1 items-center justify-center rounded-[16px] ${
          props.variant === "primary"
            ? "bg-primary group-hover:bg-primary-hover group-active:bg-primary-active"
            : "bg-secondary group-hover:bg-secondary-hover group-active:bg-secondary-active"
        }`}
      >
        <Text
          class={`text-[26px] font-semibold ${props.variant === "primary" ? "text-primary-foreground" : "text-foreground"}`}
        >
          {props.label}
        </Text>
      </View>
    </BaseButton>
  );
}
