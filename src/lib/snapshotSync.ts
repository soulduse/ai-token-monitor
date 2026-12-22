export type SyncResult = "ok" | "auth" | "invalid" | "transient";

export async function sendSnapshot(
  expected: string,
  current: () => Promise<{ user: { id: string }; access_token: string } | undefined>,
  post: (token: string) => PromiseLike<{ status: number; error: { message: string } | null }>,
): Promise<SyncResult> {
  try {
    const session = await current();
    if (!expected || !session?.access_token || session.user.id !== expected) return "auth";
    // Bind the request to the checked session even if the SDK switches accounts in flight.
    const { status, error } = await post(session.access_token);
    if (status === 401 || status === 403 || error?.message === "Not authenticated") return "auth";
    if (status === 400) return "invalid";
    return error || status < 200 || status >= 300 ? "transient" : "ok";
  } catch {
    return "transient";
  }
}
