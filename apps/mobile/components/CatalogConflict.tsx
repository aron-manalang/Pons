import type { CatalogReview, ChatThreads } from "@pons/client";
import { useState } from "react";
import { Text, View } from "react-native";
import { useAction } from "../lib/hooks";
import { space, useTheme } from "../lib/theme";
import { Button, Card, ErrorBox } from "./ui";

export function CatalogConflict({ host, repair, reload }: {
  host: string;
  repair?: ChatThreads["repair"];
  reload: () => Promise<void>;
}) {
  const t = useTheme();
  const action = useAction();
  const [review, setReview] = useState<CatalogReview | null>(null);
  return <Card>
    <View style={{ gap: space.sm }}>
      <Text accessibilityRole="alert" style={{ color: t.text }}>
        Some chats are hidden because their records conflict on {host}. Their history is saved.
      </Text>
      {repair && (review ? <>
        <Text style={{ color: t.text2 }}>
          Remove {review.copies} duplicate {review.copies === 1 ? "entry" : "entries"} for {review.chats} {review.chats === 1 ? "chat" : "chats"}?
          {" "}One identical record per chat will remain. Pending work may reappear. Messages and permissions stay in place.
        </Text>
        <Button title="Combine copies" kind="primary" busy={!!action.busy}
          onPress={() => void action.run("combine", async () => {
            try {
              await repair.apply(review);
              return "Identical copies combined. Other conflicts may still need review.";
            } finally {
              setReview(null);
              await reload();
            }
          })} />
        <Button title="Cancel" disabled={!!action.busy} onPress={() => setReview(null)} />
      </> : <Button title="Review copies" busy={!!action.busy} onPress={() => void action.run("preview", async () => {
        action.setNotice(null);
        const preview = await repair.preview();
        if (!preview) return "No identical copies can be combined safely. Review these records on the host.";
        setReview(preview);
      })} />)}
      {action.notice && <Text style={{ color: t.text2 }}>{action.notice}</Text>}
      {action.error && <ErrorBox message={action.error} />}
    </View>
  </Card>;
}
