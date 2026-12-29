# Settings

Open **Settings** from the sidebar or the tray menu. Changes are saved as soon as you make them.

| Page | What's there |
|---|---|
| **Recording** | Default microphone and system audio, auto-save, live action items, call detection. See [Recording a meeting](recording.md). |
| **Storage** | Recordings folder, disk usage, and freeing up space. See [Storage](#storage). |
| **Transcription** | Whisper model, custom vocabulary, model downloads. See [Transcription and AI models](models.md#transcription-whisper). |
| **Summary** | AI provider and model, API keys, default template, transcription language, auto-summarize. See [Transcription and AI models](models.md#language-model-for-summaries-and-ask). |
| **Templates** | Create, duplicate, and edit meeting templates, preview their layout, and choose a default. See [Editing summary templates](models.md#editing-summary-templates). |
| **Notifications** | Which desktop notifications to show. |
| **Calendar** | Calendar feeds. See [Calendar and briefs](calendar.md). |
| **Integrations** | The MCP server and the Markdown export folder. See [Using Parley with Claude (MCP)](mcp.md) and [Exporting](meetings.md#exporting). |
| **Appearance** | Theme: *Follow system*, *Light* or *Dark*. |
| **About** | Version, and links to the repository and to report an issue. |

## Storage

**Change…** picks the folder that new recordings and imports are saved in. Existing recordings stay where they are until you move them.

**Disk usage** shows the size of your recordings, AI models and database. *Folders not linked to a meeting* are usually audio left behind by meetings you deleted. Parley never removes those: check them with **Open folder** and delete the ones you don't want.

Under **Tidy up**:

- **Bring recordings together** moves recordings saved elsewhere into the recordings folder and keeps your meetings linked to them.
- **Remove raw audio** deletes the uncompressed pieces left behind when a recording couldn't be compressed, for example because FFmpeg was missing. If there's no complete compressed recording yet, Parley makes one first.
- **Compress imported audio** replaces Parley's copies of WAV and FLAC files you imported with AAC. This can't be undone and loses a little quality. The files you imported from aren't touched.

An original is only removed once its replacement has been checked. Interrupted meetings are left alone until you recover or delete them, and these jobs won't run while Parley is recording or processing a meeting.

## Notifications

Under **General**:

- **Recording notifications** turns the four recording notifications below on or off together.
- **Notification sound** asks your desktop to play its message sound with each notification.
- **Manual Do Not Disturb** silences all of Parley's notifications. Your desktop's own Do Not Disturb mode also holds them back.

Under **Events**, choose which notifications Parley shows:

| Event | Default |
|---|---|
| Recording started | Off |
| Recording stopped | Off |
| Recording paused / resumed | On |
| Transcription complete | On |
| Meeting reminders | On |
| System errors | On |

**Send test notification** checks that notifications reach your desktop.

Call-detection prompts are controlled from **Settings → Recording → Meeting detection** instead.
