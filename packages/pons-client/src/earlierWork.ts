/** Counts only. Work and its controls remain on the original host. */
export function earlierWork(row: { legacy_route?: string | null; watches?: number; awaiting_replies?: number }): string {
  if (row.legacy_route !== "@general") return "";
  const { watches = 0, awaiting_replies: replies = 0 } = row;
  return [
    Number.isSafeInteger(watches) && watches > 0 ? `${watches} ${watches === 1 ? "watch" : "watches"}` : "",
    Number.isSafeInteger(replies) && replies > 0 ? `${replies} pending ${replies === 1 ? "reply" : "replies"}` : "",
  ].filter(Boolean).join(" · ");
}
