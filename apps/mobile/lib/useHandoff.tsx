import { useFocusEffect, useRouter } from "expo-router";
import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { Modal, ScrollView, Text, View } from "react-native";
import { Button } from "../components/ui";
import { space, useTheme } from "./theme";
import { useSession } from "./session";
import type { ChatThread } from "@pons/client";
import { handoff, openCheckout, type ThreadMemory } from "./threadMemory";

/** Only a composer submit can start a new conversation. Retiring a selection
 * leaves accepted work running but prevents a delayed reply from navigating. */
export function useHandoff(memory: ThreadMemory) {
  const { client, host, me } = useSession();
  const router = useRouter();
  const active = useRef(0);
  const hostId = host?.id;
  const owner = me?.effective === "owner";
  const t = useTheme();
  const [direct, setDirect] = useState(false);
  const [paths, setPaths] = useState<string[]>([]);
  const pending = useRef<((path?: string) => void) | null>(null);
  const finish = useCallback((path?: string) => {
    if (!pending.current) return;
    pending.current(path);
    pending.current = null;
    setPaths([]);
  }, []);
  const retire = useCallback(() => {
    active.current++;
    finish();
  }, [finish]);
  useLayoutEffect(() => retire, [client, memory, hostId, owner, retire]);
  useFocusEffect(useCallback(() => {
    active.current++;
    return retire;
  }, [retire]));

  const changeCheckout = (source: ChatThread, path: string, choices: { path: string }[]) => {
    if (!owner || !hostId || !client.threads) throw new Error("Open this chat on its paired host.");
    const generation = active.current;
    return openCheckout(memory, source, path, choices, client.threads,
      () => active.current === generation,
      id => router.push({ pathname: "/thread", params: { id, hostId } }));
  };

  const checkoutPicker = (inPlace: boolean) => {
    const generation = active.current;
    return {
      active: () => active.current === generation,
      originChoices: client.threads?.originChoices,
      registry: () => client.repos(),
      choose: (choices: string[]) => new Promise<string | undefined>(resolve => {
        finish();
        pending.current = resolve;
        setDirect(inPlace);
        setPaths(choices);
      }),
    };
  };

  const transfer = (text: string, attachmentCount = 0) => {
    const generation = active.current;
    return handoff(memory, text, attachmentCount, owner && hostId ? client.threads : undefined,
      () => active.current === generation,
      id => {
        if (hostId) router.push({ pathname: "/thread", params: { id, hostId } });
      }, checkoutPicker(false));
  };

  const chooser = paths.length > 0 && (
    <Modal transparent onRequestClose={() => finish()}>
      <View style={{ flex: 1, justifyContent: "center", padding: space.lg, backgroundColor: "#0008" }}>
        <View style={{ backgroundColor: t.raised, borderRadius: 16, padding: space.lg, gap: space.sm, maxHeight: "80%" }}>
          <View style={{ flexDirection: "row", alignItems: "center" }}>
            <Text accessibilityRole="header" style={{ flex: 1, color: t.text, fontSize: 19, fontWeight: "600" }}>Choose a checkout</Text>
            <Button title="Cancel" onPress={() => finish()} />
          </View>
          <Text style={{ color: t.text2 }}>{direct ? "Choosing a checkout connects it to this chat and sends your message." : "Only the new chat will use this checkout."}</Text>
          <ScrollView keyboardShouldPersistTaps="handled" style={{ flexGrow: 0 }}>
            {paths.map(path => <Button key={path} title={path} onPress={() => finish(path)} />)}
          </ScrollView>
        </View>
      </View>
    </Modal>
  );
  return { transfer, chooser, changeCheckout, directPicker: () => checkoutPicker(true) };
}
