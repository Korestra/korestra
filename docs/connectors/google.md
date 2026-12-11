# Google Drive and Google Chat

**Google Drive** reads folders and files: Google Docs, Sheets and Slides, PDFs,
Office documents and text files, with their comments and revision history.

**Google Chat** reads spaces and their threads.

Two kinds of login:

**A service account** (`GOOGLE_DRIVE_SERVICE_ACCOUNT`,
`GOOGLE_CHAT_SERVICE_ACCOUNT`: the JSON key, or a path to it). For Drive, share
the folders the project reads with the service account's address, read only.
To act as a Workspace user instead (domain-wide delegation), set
`GOOGLE_DRIVE_SUBJECT` / `GOOGLE_CHAT_SUBJECT` and allow the service account,
in the Admin console, these scopes only:

- Drive: `https://www.googleapis.com/auth/drive.readonly`
- Chat: `https://www.googleapis.com/auth/chat.spaces.readonly`,
  `https://www.googleapis.com/auth/chat.messages.readonly`

Google Chat needs the user to act as.

**Sign in with Google** asks for `openid`, `email` and the same read-only
scopes.

Google Chat direct messages and group chats are private: they are read only in
a chat of the person whose Google login reads them, and never by the project
agent.
