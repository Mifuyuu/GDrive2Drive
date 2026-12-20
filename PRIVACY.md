# Privacy in GDrive2Drive

December 20, 2026

## In short

The app runs on your PC. It has no server of its own, no ads and no tracking. Your files go directly between your PC and Google.

## What the app can reach

With your permission: the files in your Google Drive, how much storage is used, and the email address of the account. It uses them only to show you the drive and the app's window. It does not read your photos in Google Photos or your mail.

## What stays on this PC

In the folder %LOCALAPPDATA%\GDrive2Drive:

- a cache of files you opened or saved, which is not encrypted;
- your settings, and how much was uploaded on each day;
- a log, which can contain names of files.

Your sign-in is in Windows Credential Manager, which encrypts it.

Your email address is not stored. The window shows only a part of it.

## Who receives data

Google, whose privacy policy applies: https://policies.google.com/privacy. The app's authors receive nothing, and nothing is sold or shared. If your copy of the app came with a built-in key, the owner of that key can see in Google Cloud how much the app is used in total, but not your files.

The app looks for new versions on GitHub, at its start and once a day, and downloads them from there. GitHub then sees your IP address, as with any visit, but nothing about you or your files: https://docs.github.com/site-policy/privacy-policies/github-general-privacy-statement. Turn off Update automatically to look only when you ask.

If you choose Install WinFsp, Windows downloads it with winget.

The app's use of information received from Google APIs adheres to the Google API Services User Data Policy, including the Limited Use requirements: https://developers.google.com/terms/api-services-user-data-policy

## How to remove it

Sign out in the app removes the sign-in and the cache. The settings, the log and the upload counts stay until you delete the folder above.

You can also end the app's access to your account at https://myaccount.google.com/connections.
