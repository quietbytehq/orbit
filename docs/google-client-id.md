# Use your own Google client ID with Orbit

Orbit signs in to Google Drive through rclone. By default rclone uses a sign-in app that many
people share. When Google gets too many sign-ins through it, Google shows
**"Access blocked: Authorization Error — Error 403: rate_limit_exceeded"**.

Waiting and trying again later sometimes works. The reliable fix is a Google client ID of your own.
It is free, and it takes about ten minutes.

## 1. Create a Google Cloud project

1. Go to <https://console.cloud.google.com/> and sign in with your Google account.
2. Create a new project, for example "Orbit for me".

## 2. Turn on the Google Drive API

1. In the project, open **APIs & Services → Library**.
2. Search for **Google Drive API** and click **Enable**.

## 3. Set up the sign-in screen

1. Open **Google Auth Platform** (older consoles call it **OAuth consent screen**).
2. Choose **External** as the audience and fill in an app name and your email.
3. Under **Data access** (or **Scopes**), add `https://www.googleapis.com/auth/drive`
   (or `drive.readonly` if you only want read access).
4. Under **Audience** (or **Test users**), add your own Google address as a test user.

While the app is in testing mode, Google may ask you to sign in again every 7 days. To stop that,
publish the app (**Audience → Publish app**). Google then shows an "unverified app" warning the
first time you sign in; that is expected for a personal client.

## 4. Create the client

1. Open **Clients** (or **Credentials → Create credentials → OAuth client ID**).
2. Choose application type **Desktop app** and create it.
3. Copy the **client ID** (it ends in `.apps.googleusercontent.com`) and the **client secret**.

## 5. Use it in Orbit

1. In Orbit, add a new Google Drive storage.
2. Paste the two values into **Your own Google client ID** and **Your own Google client secret**.
3. Sign in as usual.

Orbit hands both values to rclone, which keeps them in its own configuration file on your computer.
They are never sent to Orbit's authors.

More background: rclone's guide, "Making your own client_id",
<https://rclone.org/drive/#making-your-own-client-id>.
