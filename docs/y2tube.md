# Y2Tube

Y2Tube browses an owner's approved video catalog and saves H.264/AAC MP4s for offline playback. It uses Reborn's keyboard, click wheel, skins and player. The backend is an independently hosted service. Choose a server you operate or trust. [Backend and API documentation](https://github.com/Lord-Funion/Y2Tube/tree/feat/y2tube/docs)

## Enable Y2Tube

Use an owner-authorized development shell to create `/data/reborn/y2tube` with mode `0700`. Place `settings.json` there with mode `0600`. Enter your server's HTTPS API base and its bearer token in the file. The URL must end in `/y2tube`. Keep the settings file private and exclude it from shared media and backups you send to others.

```json
{
  "api_url": "https://media.example.com/y2tube",
  "token": "",
  "quality": 360,
  "delete_after_playback": true
}
```

Restart Reborn and open **Home → Y2Tube**. A valid owner-configured API URL makes the Home entry visible. A token is required for network requests. Changing the server in Y2Tube settings clears the previous token. Update the pairing file and restart to use the new server. Authentication does not affect playback of saved videos.

## Downloads and storage

Search your server's catalog or enter a YouTube video ID or URL. Open a video to view its details and start a download. Select a job on **Download Queue** to cancel it. The shelf allows up to 64 MiB per file and 256 MiB in total. Files stay in Reborn's private data directory. A completed transfer appears in **Downloaded Videos**. An interrupted transfer is cleaned up when the shelf next opens.

Turn off **Delete after playback** to keep videos for offline viewing. Automatic deletion requires the playback completion event and release of the media file. Interrupted playback retains its copy. You can also delete a saved video from its details page.

Only make available media you are authorized to download and store offline. For YouTube sources, the operator is responsible for the permissions covering automated access, downloading and offline delivery. Device playback and hardware performance still need validation on a matching Y2.
