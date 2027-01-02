import { workerReadWindow } from "../../../packages/pons-client/src/workerNotice.ts";
import { Decisions } from "../components/Decisions";
import type { DecisionChoice, ChatStatus, ChatThread, ChatThreads, ThreadApproval, RepoEntry } from "@pons/client";
import { Stack, useLocalSearchParams } from "expo-router";
import { useState } from "react";
import { ScrollView, Text, TextInput, View } from "react-native";
import { ProjectWorkers } from "../components/ProjectWorkers";
import { OperationDetails } from "../components/OperationDetails";
import { ThreadRequest } from "../components/ThreadRequest";
import { ChatView } from "../components/Chat";
import { Button, Empty, ErrorBox, Spinner, headerAction } from "../components/ui";
import { useHandoff } from "../lib/useHandoff";
import { threadPollMs } from "../lib/chatPoll";
import { useFollowChat, useReadPosition } from "../lib/chat";
import { confirm } from "../lib/confirm";
import { useAction } from "../lib/hooks";
import { useSession } from "../lib/session";
import { replyGuard, displayTitle, sendOnce, sessionKey, threadMemory, type ThreadMemory } from "../lib/threadMemory";
import { space, useTheme } from "../lib/theme";

export default function ThreadScreen() {
  const { host, client, me } = useSession();
  const { id, hostId } = useLocalSearchParams<{ id: string; hostId: string }>();
  if (!host || host.id !== hostId || !id || !client.threads || me?.effective !== "owner") {
    return <Empty>Open this chat from its paired host.</Empty>;
  }
  return <Conversation key={JSON.stringify([sessionKey(client), me.id, id])} api={client.threads} id={id} memory={threadMemory(client, id)} />;
}

function Conversation({ api, id, memory }: { api: ChatThreads; id: string; memory: ThreadMemory }) {
  const t = useTheme();
  const { client } = useSession();
  const [focusRequest, setFocusRequest] = useState<{ id: number }>();
  const [editing, setEditing] = useState(false);
  const [title, setTitle] = useState("");
  const [picker, setPicker] = useState<{ source: string | null; choices: RepoEntry[] } | null>(null);
  const action = useAction();
  const { transfer, chooser, changeCheckout, directPicker } = useHandoff(memory);
  // Repository events may belong to a different chat on the same project.
  // Follow only this thread's cursor and publish metadata with its log.
  const [workerRead] = useState(workerReadWindow);
  const chat = useFollowChat<ChatStatus & { thread: ChatThread; sendCursor?: string; requests?: ThreadApproval[]; pendingResult: boolean }>(id, async since => {
    const { thread, log, send_cursor } = await api.open(id, since);
    const waiting = log.status.approvals?.some(a => a.status === "pending")
      ? await api.waiting(id).catch(() => null) : null;
    return { entries: log.entries, status: { ...log.status, thread, sendCursor: send_cursor, pendingResult: workerRead(log.status), requests: waiting?.approvals } };
  }, null, threadPollMs);
  const thread = chat.status?.thread;
  useReadPosition(thread ? memory : undefined, chat.entries.at(-1)?.seq);
  if (!thread) return chat.error ? <ErrorBox message={chat.error} /> : <Spinner />;

  const guard = replyGuard(thread, chat.status?.sendCursor, !!chat.error);
  const cards = chat.error || thread.archived || thread.legacy_route ? []
    : chat.status?.decisions?.filter(card => api.canResolve(id, card)) ?? [];
  // The Undo timer retains this render's card and receipt across polling.
  const resolve = async (number: number, choice: DecisionChoice | "dismiss") => {
    const card = cards.find(d => d.id === number);
    if (!card) throw new Error("Refresh this decision.");
    const done = await api.resolveDecision(id, card, choice);
    if (done.state !== "open") chat.closeDecision(done);
    await chat.refresh();
  };
  const repos = picker?.source === thread.repo ? picker?.choices : null;
  const update = (perform: () => Promise<ChatThread>) => action.run("update", async () => {
    await perform();
    setEditing(false);
    setPicker(null);
    await chat.refresh();
  });
  const archive = async () => {
    if (thread.archived) return update(() => api.restore(id));
    if (await confirm("Archive chat?", "Ongoing work continues. You can restore the chat from Archived.", "Archive")) {
      await update(() => api.archive(id));
    }
  };
  const toggle = () => {
    setTitle(thread.title);
    setPicker(null);
    setEditing(!editing);
    action.setError(null);
  };

  return <>
    <Stack.Screen options={{ title: displayTitle(memory, thread.title), ...headerAction(t, editing ? "Done" : "Options", toggle) }} />
    {editing && <ScrollView keyboardShouldPersistTaps="handled" style={{ flexGrow: 0, maxHeight: "45%" }}
      contentContainerStyle={{ paddingHorizontal: space.lg, gap: space.sm }}>
      <View style={{ flexDirection: "row", alignItems: "center" }}>
        <TextInput value={title} onChangeText={setTitle} accessibilityLabel="Chat title"
          style={{ color: t.text, backgroundColor: t.raised, padding: 12, borderRadius: 12, flex: 1, fontSize: 16 }} />
        <Button title="Rename" disabled={!!action.busy || !title.trim() || title === thread.title}
          onPress={() => void update(() => api.rename(id, title))} />
      </View>
      {thread.repo && <Text style={{ color: t.text2 }}>{thread.repo}</Text>}
      {!thread.archived && <Button title={repos ? "Cancel" : thread.repo ? "Use another repository" : "Connect repository"}
        disabled={!!action.busy} onPress={() => {
          if (repos) return setPicker(null);
          void action.run("repos", async () => setPicker({
            source: thread.repo, choices: (await client.repos()).filter(r => r.path !== thread.repo),
          }));
        }} />}
      {!thread.archived && repos && <>
        <Text style={{ color: t.text2 }}>{!repos.length ? "No other repositories registered on this host."
          : thread.repo ? "Choose a repository to open a blank chat. Messages, drafts and running work stay here."
          : "Connecting keeps your chat here. You’ll review each worker request."}</Text>
        {repos.map(repo => <Button key={repo.path} title={repo.path} disabled={!!action.busy}
          onPress={() => {
            if (!thread.repo) return void update(() => api.connect(id, repo.path));
            void action.run("checkout", async () => {
              await changeCheckout(thread, repo.path, repos);
              setPicker(null);
              setEditing(false);
            });
          }} />)}
      </>}
      {thread.repo && <ProjectWorkers threads={api} threadId={id} />}
      <OperationDetails api={api} id={id} />
      <Button title={thread.archived ? "Restore" : "Archive"} disabled={!!action.busy} onPress={() => void archive()} />
      {action.error && <ErrorBox message={action.error} />}
    </ScrollView>}
    {chooser}
    <ChatView entries={chat.entries} status={chat.status} error={chat.error}
      autoFocus memory={memory} canAnswer={false}
      renderPending={approval => {
        const card = chat.status?.requests?.find(a => a.id === approval.id && a.created_at === approval.created_at);
        return card && !chat.error && <ThreadRequest key={card.receipt} card={card} api={api} inChat reload={chat.refresh} />;
      }}
      onDecision={cards.length ? id => setFocusRequest({ id }) : undefined}
      aboveComposer={<>
        {cards.length > 0 && <Decisions repo={`thread:${id}`} decisions={cards} focusRequest={focusRequest}
          answer={resolve} dismiss={number => resolve(number, "dismiss")} />}
        {thread.repo && !editing && <Text numberOfLines={1} ellipsizeMode="head"
          style={{ color: t.text2, fontSize: 13, paddingVertical: space.xs }} onPress={toggle}
          accessibilityRole="button" accessibilityLabel={`Repository options for ${thread.repo}`}>{thread.repo}</Text>}
        {thread.origin === "discord" && (
          <Text style={{ color: t.text2, fontSize: 13, lineHeight: 18, paddingVertical: space.xs }}>
            Discord requests get private replies. Messages here aren’t automatically sent to Discord, but later Discord requests can use this chat’s context.
          </Text>
        )}
      </>}
      cantSend={thread.archived ? "Restore this chat in Options to send messages." : null}
      sendPaused={guard.reason}
      empty="What would you like to explore?"
      onSend={async text => {
        const cursor = guard.cursor;
        if (!cursor) return false as const;
        const result = await transfer(text);
        if (result) return result === "cancelled" ? false as const : undefined;
        const messageId = await sendOnce(memory, text, async (request, repo) => {
          try {
            return await api.send(id, request, text, repo, cursor);
          } catch (error) {
            await chat.refresh();
            throw error;
          }
        }, directPicker());
        if (messageId === false) return false as const;
        await chat.refresh();
        return messageId;
      }}
      onStop={async () => {
        await api.stop(id);
        await chat.refresh();
      }}
    />
  </>;
}
