type TimeSpec = string;
type ChatRef = string | ChatHandle | { id: string };

interface Chat {
  id: string;
  name: string | null;
  kind: "chat" | "channel" | "meeting" | "team" | "community" | "system" | string;
  topic: string | null;
  teamId: string | null;
  messageCount: number;
  lastActivity: string | null;
  lastActivityMs: number | null;
  otherMatches?: ChatMatch[];
}

interface ChatMatch {
  id: string;
  name: string | null;
  kind: string;
}

interface ChatHandle extends Chat {
  messages(opts?: MessagesOpts): MessagesResponse;
  search(query?: string | SearchOpts, opts?: SearchOpts): SearchResponse;
  files(opts?: string | FilesOpts): FilesResponse;
  members(opts?: { live?: boolean }): MembersResponse;
  threads(opts?: ThreadsOpts): ThreadsResponse;
  pinned(opts?: { limit?: number }): PinnedResponse;
  drafts(opts?: { scheduled?: boolean; scheduledOnly?: boolean; limit?: number }): DraftsResponse;
  mentions(opts?: MentionsOpts): MentionsResponse;
  changes(opts?: ChangesOpts): ChangesResponse;
  export(opts?: ExportChatOpts): string;
  backfill(opts?: BackfillOpts): Record<string, unknown>;
  send(text: string, opts?: SendOpts): SendResponse;
  createDraft(text: string, opts?: DraftOpts): WriteResponse;
  rename(topic: string, opts?: { dryRun?: boolean }): WriteResponse;
  addMember(person: string, opts?: { dryRun?: boolean }): WriteResponse;
  removeMember(person: string, opts?: { dryRun?: boolean }): WriteResponse;
  markRead(opts?: { dryRun?: boolean }): WriteResponse;
  markUnread(opts?: { dryRun?: boolean }): WriteResponse;
  mute(opts?: { dryRun?: boolean }): WriteResponse;
  unmute(opts?: { dryRun?: boolean }): WriteResponse;
}

interface Message {
  id: string;
  chatId: string;
  threadId: string | null;
  isReply: boolean;
  time: string | null;
  timeMs: number | null;
  sender: string | null;
  senderId: string | null;
  kind: string;
  text: string;
  subject: string | null;
  importance: string | null;
  edited: boolean;
  deleted: boolean;
  reactions: Array<Record<string, unknown>>;
  attachments: Array<Record<string, unknown>>;
  editedAt: string | null;
  deletedAt: string | null;
  deletedBy: string | null;
  history?: Array<Record<string, unknown>>;
}

interface SearchResult extends Message {
  chatName: string | null;
  chatKind: string | null;
  snippet: string | null;
}

interface Attachment {
  kind: "file" | "image" | "link" | string;
  name: string | null;
  type: string | null;
  url: string | null;
  time: string | null;
  timeMs: number | null;
  sender: string | null;
  senderId: string | null;
  chatId: string;
  chatName: string | null;
  chatKind: string | null;
  messageId: string;
  threadId: string | null;
  messageDeleted: boolean;
  messageText: string;
  localPath: string | null;
}

interface Person {
  id: string;
  name: string | null;
  email: string | null;
  jobTitle: string | null;
  department: string | null;
  kind: string | null;
  messagesInArchive: number;
}

interface PersonDetail {
  person: Person;
  sharedChats: Chat[];
  totalSharedChats: number;
  recentFiles: Attachment[];
  totalAttachments: number;
  otherMatches: Person[];
}

interface Member {
  id: string;
  name: string | null;
  email: string | null;
  jobTitle: string | null;
  department: string | null;
  kind: string | null;
  messagesInChat: number;
  departed?: boolean;
}

interface ThreadSummary {
  threadId: string;
  subject: string | null;
  sender: string | null;
  senderId: string | null;
  preview: string;
  startedAt: string | null;
  startedAtMs: number | null;
  lastReplyAt: string | null;
  lastReplyAtMs: number | null;
  lastReplySender: string | null;
  lastReplyPreview: string | null;
  replyCount: number;
  messageCount: number;
  participants: string[];
}

interface Mention {
  messageId: string;
  chatId: string;
  chatName: string | null;
  chatKind: string | null;
  threadId: string | null;
  time: string | null;
  timeMs: number | null;
  sender: string | null;
  senderId: string | null;
  text: string;
  isRead: boolean | null;
}

interface Change extends Message {
  chatName: string | null;
  chatKind: string | null;
  history: Array<Record<string, unknown>>;
}

interface CallRecord {
  id: string;
  time: string | null;
  timeMs: number | null;
  endTime: string | null;
  durationSeconds: number | null;
  durationMs: number | null;
  direction: string | null;
  callType: string | null;
  state: string | null;
  originator: Record<string, unknown> | null;
  target: Record<string, unknown> | null;
  participants: Array<Record<string, unknown>>;
  chatId: string | null;
  chatName: string | null;
}

interface Meeting {
  id: string;
  subject: string | null;
  start: string | null;
  startMs: number | null;
  end: string | null;
  endMs: number | null;
  organizer: string | null;
  organizerEmail: string | null;
  location: string | null;
  isOnlineMeeting: boolean;
  joinUrl: string | null;
  myResponse: string | null;
  showAs: string | null;
  chatId: string | null;
  attendees: Array<Record<string, unknown>>;
  preview: string | null;
}

interface InboxUnreadChat {
  chatId: string;
  chatName: string;
  kind: string;
  unreadCount: number;
  lastMessageId: string | null;
  lastMessageAt: string | null;
  lastMessageMs: number | null;
  lastSender: string | null;
  lastText: string | null;
  readUpTo: string | null;
}

interface InboxAwaitingReply {
  chatId: string;
  chatName: string;
  kind: string;
  lastMessageId: string | null;
  lastMessageAt: string | null;
  lastMessageMs: number | null;
  lastSender: string | null;
  lastSenderId: string | null;
  lastText: string | null;
  unread: boolean;
}

interface InboxResponse {
  me: { id: string | null; name: string | null } | null;
  since: string | null;
  unreadChats: InboxUnreadChat[];
  awaitingReply: InboxAwaitingReply[];
  mentions: Mention[];
  unreadActivities: Array<Record<string, unknown>>;
  counts: {
    unreadChats: number;
    awaitingReply: number;
    mentions: number;
    unreadActivities: number;
  };
}

interface DigestResponse {
  since: string | null;
  me: { id: string | null; name: string | null } | null;
  counts: Record<string, number>;
  unreadChats: InboxUnreadChat[];
  awaitingReply: InboxAwaitingReply[];
  mentions: Mention[];
  changes: Change[];
  missedCalls: CallRecord[];
  meetings: Meeting[];
  recaps: Array<Record<string, unknown>>;
  archiveFreshness: Record<string, unknown>;
}

interface StatusResponse {
  healthy: boolean;
  problems: string[];
  archive: { path: string; sizeBytes: number };
  counts: { messages: number; chats: number; people: number; revisions: number; attachments: number };
  range: { oldest: string | null; newest: string | null };
  lastChecked: string | null;
  lastSync: Record<string, unknown> | null;
  lastSuccessfulSync: Record<string, unknown> | null;
  backups: Record<string, unknown>;
  graphAuth: AuthStatus;
}

interface AuthStatus {
  authenticated: boolean;
  account: string | null;
  tenant: string;
  clientId: string;
  scopes: string[];
  sharedFilesAccess: boolean;
  expiresAt: string | null;
  accessTokenValid: boolean;
  hasRefreshToken: boolean;
  storage: "keychain" | "file" | string;
  error?: string;
}

interface DoctorCheck {
  name: string;
  ok: boolean;
  summary: string;
  hint: string | null;
}

interface DoctorResponse {
  ok: boolean;
  version: string;
  schemaVersion: number;
  checks: DoctorCheck[];
}

interface ChatsResponse {
  chats: Chat[];
  total: number;
}

interface MessagesResponse {
  chat: Chat;
  messages: Message[];
  matched: number;
  truncated: boolean;
  aroundMessageId?: string;
  otherMatches?: ChatMatch[];
}

interface SearchResponse {
  query: string | null;
  chat: Chat | null;
  senders: Array<Record<string, unknown>> | null;
  results?: SearchResult[];
  matched: number;
  truncated?: boolean;
  countOnly?: boolean;
}

interface FilesResponse {
  chat: Chat | null;
  senders: Array<Record<string, unknown>> | null;
  attachments: Attachment[];
  matched: number;
  truncated: boolean;
}

interface MembersResponse {
  chat: Chat;
  members: Member[];
  total: number;
  otherMatches?: ChatMatch[];
}

interface ThreadsResponse {
  chat: Chat;
  threads: ThreadSummary[];
  matched: number;
  truncated: boolean;
  otherMatches?: ChatMatch[];
}

interface PeopleResponse {
  people: Person[];
}

interface MentionsResponse {
  me: string | null;
  chat: Chat | null;
  mentions: Mention[];
  matched: number;
  truncated: boolean;
}

interface ChangesResponse {
  chat: Chat | null;
  changes: Change[];
  matched: number;
  truncated: boolean;
}

interface CallsResponse {
  calls: CallRecord[];
  matched: number;
  truncated: boolean;
}

interface MeetingsResponse {
  meetings: Meeting[];
  matched: number;
  truncated: boolean;
}

interface RecapsResponse {
  recaps: Array<Record<string, unknown>>;
  matched: number;
  truncated: boolean;
}

interface SavedResponse {
  saved: Array<Record<string, unknown>>;
  matched: number;
  truncated: boolean;
}

interface PinnedResponse {
  chat: Chat | null;
  pinned: Array<Record<string, unknown>>;
  matched: number;
  truncated: boolean;
}

interface DraftsResponse {
  chat: Chat | null;
  drafts: Array<Record<string, unknown>>;
  matched: number;
  truncated: boolean;
}

interface RemindersResponse {
  reminders: Array<Record<string, unknown>>;
  matched: number;
  truncated: boolean;
}

interface PresenceResponse {
  ok: boolean;
  self: boolean;
  availability?: string;
  activity?: string;
  isOutOfOffice?: boolean;
  statusMessage?: { message: string; expiry?: string | null } | null;
  workLocation?: { location: string; expiry?: string | null } | null;
  forcedAvailability?: { availability: string; activity?: string | null; expiry?: string | null } | null;
  lastActiveTime?: string | null;
  deviceType?: string | null;
  presence?: Array<{
    mri: string;
    name: string;
    availability: string;
    activity: string;
    statusMessage?: unknown;
  }>;
}

interface OutOfOfficeResponse {
  ok: boolean;
  status: "disabled" | "alwaysEnabled" | "scheduled" | string;
  enabled: boolean;
  externalAudience: "none" | "contactsOnly" | "all" | string;
  internalMessage: string;
  externalMessage: string;
  internalReplyMessage: string;
  externalReplyMessage: string;
  scheduledStartDateTime?: { dateTime: string; timeZone: string } | null;
  scheduledEndDateTime?: { dateTime: string; timeZone: string } | null;
  raw?: Record<string, unknown>;
}

interface SetOooOpts {
  externalMessage?: string;
  externalAudience?: "all" | "contacts-only" | "none";
  start?: TimeSpec;
  end?: TimeSpec;
  for?: TimeSpec;
  expires?: TimeSpec;
  dryRun?: boolean;
}

interface FetchFileResponse {
  dryRun?: boolean;
  path: string;
  sizeBytes?: number;
  contentType?: string;
  url?: string;
  name?: string;
  kind?: string;
  source?: string;
}

interface WriteResponse {
  ok: boolean;
  dryRun: boolean;
  archiveVisible?: boolean;
  [key: string]: unknown;
}

interface SendResponse extends WriteResponse {
  sent: boolean;
  scheduled?: boolean;
  restricted?: boolean;
  allowed?: boolean;
  conversationId: string;
  chatName: string;
  messageId?: string;
  files?: Array<{ name: string; contentType: string; sizeBytes: number }>;
  images?: Array<{ name: string; contentType: string; sizeBytes: number }>;
}

interface ChatsOpts {
  query?: string;
  grep?: string;
  kind?: "chat" | "channel" | "meeting" | "team" | "community" | "system";
  member?: string;
  limit?: number;
  includeSystem?: boolean;
  all?: boolean;
}

interface MessagesOpts {
  since?: TimeSpec;
  until?: TimeSpec;
  from?: string;
  sender?: string;
  limit?: number;
  thread?: string;
  history?: boolean;
  events?: boolean;
  includeEvents?: boolean;
  around?: string;
  context?: number;
  live?: boolean;
}

interface AroundOpts {
  context?: number;
  chat?: ChatRef;
  events?: boolean;
  includeEvents?: boolean;
  thread?: string;
  history?: boolean;
}

interface SearchOpts {
  query?: string;
  chat?: ChatRef;
  from?: string;
  sender?: string;
  since?: TimeSpec;
  until?: TimeSpec;
  limit?: number;
  sort?: "recent" | "relevance";
  relevance?: boolean;
  events?: boolean;
  includeEvents?: boolean;
  history?: boolean;
  includeHistory?: boolean;
  count?: boolean;
  countOnly?: boolean;
  hasAttachments?: boolean;
}

interface FilesOpts {
  query?: string;
  grep?: string;
  chat?: ChatRef;
  from?: string;
  sender?: string;
  kind?: "file" | "image" | "link";
  type?: string;
  fileType?: string;
  ext?: string;
  since?: TimeSpec;
  until?: TimeSpec;
  limit?: number;
}

interface ThreadsOpts {
  since?: TimeSpec;
  until?: TimeSpec;
  limit?: number;
}

interface MentionsOpts {
  since?: TimeSpec;
  until?: TimeSpec;
  chat?: ChatRef;
  unread?: boolean;
  unreadOnly?: boolean;
  limit?: number;
}

interface ChangesOpts {
  since?: TimeSpec;
  until?: TimeSpec;
  chat?: ChatRef;
  what?: "all" | "edited" | "deleted";
  edited?: boolean;
  deleted?: boolean;
  limit?: number;
}

interface ExportChatOpts {
  since?: TimeSpec;
  until?: TimeSpec;
  from?: string;
  sender?: string;
  thread?: string;
  events?: boolean;
  includeEvents?: boolean;
  history?: boolean;
}

interface BackfillOpts {
  all?: boolean;
  since?: TimeSpec;
  maxPages?: number;
  pageSize?: number;
  conversationsOnly?: boolean;
}

interface HydrateOpts {
  chat?: ChatRef;
  people?: string | string[];
  missingOnly?: boolean;
  calendar?: boolean;
  since?: TimeSpec;
  until?: TimeSpec;
}

interface FetchFileOpts {
  target?: string;
  chat?: ChatRef;
  message?: string;
  messageId?: string;
  index?: number;
  all?: boolean;
  out?: string;
  forceDownload?: boolean;
  graph?: boolean;
  dryRun?: boolean;
  maxBytes?: number;
}

interface SendOpts {
  markdown?: boolean;
  html?: boolean;
  format?: "plain" | "markdown" | "html";
  mention?: string | string[];
  mentions?: string | string[];
  quote?: string;
  replyTo?: string;
  subject?: string;
  important?: boolean;
  urgent?: boolean;
  importance?: "normal" | "important" | "urgent";
  files?: string | string[];
  images?: string | string[];
  clientMessageId?: string;
  idempotencyKey?: string;
  at?: TimeSpec;
  sendAt?: TimeSpec;
  dryRun?: boolean;
}

interface DraftOpts {
  markdown?: boolean;
  html?: boolean;
  format?: "plain" | "markdown" | "html";
  mention?: string | string[];
  mentions?: string | string[];
  replyTo?: string;
  subject?: string;
  important?: boolean;
  urgent?: boolean;
  importance?: "normal" | "important" | "urgent";
  at?: TimeSpec;
  sendAt?: TimeSpec;
  idempotencyKey?: string;
  dryRun?: boolean;
}

interface EditOpts {
  chat?: ChatRef;
  markdown?: boolean;
  html?: boolean;
  format?: "plain" | "markdown" | "html";
  dryRun?: boolean;
}

interface ForwardOpts {
  fromChat?: ChatRef;
  comment?: string;
  markdown?: boolean;
  html?: boolean;
  format?: "plain" | "markdown" | "html";
  idempotencyKey?: string;
  dryRun?: boolean;
}

declare function status(): StatusResponse;
declare function inbox(opts?: { since?: TimeSpec; limit?: number }): InboxResponse;
declare function digest(opts?: { since?: TimeSpec; limit?: number }): DigestResponse;
declare function chats(opts?: string | ChatsOpts): ChatsResponse;
declare function chat(nameOrId: ChatRef): ChatHandle;
declare function messages(chat: ChatRef, opts?: MessagesOpts): MessagesResponse;
declare function around(msgId: string, opts?: number | AroundOpts): MessagesResponse;
declare function message(msgId: string, opts?: { chat?: ChatRef; live?: boolean }): { chat: Chat; message: Message };
declare function search(query?: string | SearchOpts, opts?: SearchOpts): SearchResponse;
declare function threads(chat: ChatRef, opts?: ThreadsOpts): ThreadsResponse;
declare function members(chat: ChatRef, opts?: { live?: boolean }): MembersResponse;
declare function people(query?: string | { query?: string; grep?: string; limit?: number; bots?: boolean; includeBots?: boolean }, opts?: { limit?: number; bots?: boolean; includeBots?: boolean }): PeopleResponse;
declare function person(nameOrEmail: string, opts?: { limit?: number }): PersonDetail;
declare function files(opts?: string | FilesOpts): FilesResponse;
declare function mentions(opts?: MentionsOpts): MentionsResponse;
declare function changes(opts?: ChangesOpts): ChangesResponse;
declare function calls(opts?: { since?: TimeSpec; until?: TimeSpec; with?: string; person?: string; missed?: boolean; missedOnly?: boolean; limit?: number }): CallsResponse;
declare function meetings(opts?: string | { since?: TimeSpec; until?: TimeSpec; query?: string; grep?: string; limit?: number }): MeetingsResponse;
declare function recaps(opts?: string | { since?: TimeSpec; until?: TimeSpec; query?: string; grep?: string; limit?: number }): RecapsResponse;
declare function saved(opts?: { includeUnsaved?: boolean; limit?: number }): SavedResponse;
declare function pinned(opts?: string | { chat?: ChatRef; limit?: number }): PinnedResponse;
declare function drafts(opts?: string | { chat?: ChatRef; scheduled?: boolean; scheduledOnly?: boolean; limit?: number }): DraftsResponse;
declare function reminders(opts?: { limit?: number }): RemindersResponse;
declare function records(source?: string | { source?: string; key?: string; since?: TimeSpec; allVersions?: boolean; limit?: number }, opts?: { key?: string; since?: TimeSpec; allVersions?: boolean; limit?: number }): Record<string, unknown>;
declare function exportChat(chat: ChatRef, opts?: ExportChatOpts): string;
declare function doctor(): DoctorResponse;
declare function stats(opts?: { since?: string; errors?: boolean; raw?: boolean }): Record<string, unknown>;
declare function authStatus(): AuthStatus;
declare function liveStatus(): Record<string, unknown>;
declare function sync(opts?: { force?: boolean }): Record<string, unknown>;
declare function backfill(chat?: ChatRef | BackfillOpts, opts?: BackfillOpts): Record<string, unknown>;
declare function hydrate(opts: string | HydrateOpts): Record<string, unknown>;
declare function presence(people?: string | string[]): PresenceResponse;
declare function fetchFile(target?: string | FetchFileOpts, opts?: FetchFileOpts): FetchFileResponse | { files: FetchFileResponse[] };
declare function download(target?: string | FetchFileOpts, opts?: FetchFileOpts): FetchFileResponse | { files: FetchFileResponse[] };

declare function send(target: ChatRef, text: string, opts?: SendOpts): SendResponse;
declare function edit(msgId: string, text: string, opts?: EditOpts): WriteResponse;
declare function deleteMessage(msgId: string, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function forward(msgId: string, toChat: ChatRef, opts?: ForwardOpts): WriteResponse;
declare function createDraft(target: ChatRef, text: string, opts?: DraftOpts): WriteResponse;
declare function updateDraft(draftId: string, target: ChatRef, text: string, opts?: DraftOpts): WriteResponse;
declare function deleteDraft(draftId: string, opts?: { dryRun?: boolean }): WriteResponse;
declare function react(msgId: string, reaction: string, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function unreact(msgId: string, reaction: string, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function pin(msgId: string, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function unpin(msgId: string, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function save(msgId: string, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function unsave(msgId: string, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function remind(msgId: string, at: TimeSpec, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function unremind(msgId: string, opts?: { chat?: ChatRef; dryRun?: boolean }): WriteResponse;
declare function createChat(people: string | string[], opts?: { topic?: string; dryRun?: boolean }): WriteResponse;
declare function renameChat(chat: ChatRef, topic: string, opts?: { dryRun?: boolean }): WriteResponse;
declare function addMember(chat: ChatRef, person: string, opts?: { dryRun?: boolean }): WriteResponse;
declare function removeMember(chat: ChatRef, person: string, opts?: { dryRun?: boolean }): WriteResponse;
declare function markRead(chat: ChatRef, opts?: { dryRun?: boolean }): WriteResponse;
declare function markUnread(chat: ChatRef, opts?: { dryRun?: boolean }): WriteResponse;
declare function mute(chat: ChatRef, opts?: { dryRun?: boolean }): WriteResponse;
declare function unmute(chat: ChatRef, opts?: { dryRun?: boolean }): WriteResponse;
declare function setPresence(availability: "available" | "busy" | "dnd" | "brb" | "away" | "offline" | "reset", opts?: { for?: TimeSpec; dryRun?: boolean }): WriteResponse;
declare function setStatusMessage(text: string, opts?: { for?: TimeSpec; dryRun?: boolean }): WriteResponse;
declare function clearStatusMessage(opts?: { dryRun?: boolean }): WriteResponse;
declare function setWorkLocation(location: "office" | "remote" | "time-off" | "clear", opts?: { for?: TimeSpec; dryRun?: boolean }): WriteResponse;
declare function ooo(): OutOfOfficeResponse;
declare function setOoo(text: string, opts?: SetOooOpts): WriteResponse;
declare function clearOoo(opts?: { dryRun?: boolean }): WriteResponse;

declare function discover(query?: string): { items: Array<{ name: string; kind: string; signature: string }> };
declare function types(name?: string): string;
declare function shape(val: unknown, maxDepth?: number): unknown;
declare function help(topic?: string): string;
declare const state: Record<string, unknown>;
