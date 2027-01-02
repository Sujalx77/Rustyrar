# macOS signing and notarization

The macOS release job signs and notarizes the DMG when Apple secrets are set.
Without the secrets, the build still works and uses an ad-hoc signature. Then
Gatekeeper warns on first open.

## 1. Get a Developer ID Application certificate

You need a paid Apple Developer Program account and a Mac.

1. Open **Keychain Access** on the Mac.
2. Choose **Keychain Access → Certificate Assistant → Request a Certificate
   From a Certificate Authority**. Save the `.certSigningRequest` file to disk.
3. Go to <https://developer.apple.com/account/resources/certificates/list>,
   click **+**, and choose **Developer ID Application**.
4. Upload the `.certSigningRequest` file and download the new `.cer` file.
5. Double-click the `.cer` file to add it to the **login** keychain.

## 2. Export the certificate as a `.p12` file

1. In **Keychain Access**, open **login → My Certificates**.
2. Right-click **Developer ID Application: Your Name (TEAMID)** and choose
   **Export "Developer ID Application: ..."**.
3. Choose **Personal Information Exchange (.p12)** and set a password. Remember
   this password. You need it for `MACOS_CERTIFICATE_PASSWORD`.
4. Turn the file into base64 text for the GitHub secret:

   ```sh
   base64 -i cert.p12 | pbcopy
   ```

5. Copy the identity name for `MACOS_SIGN_IDENTITY`:

   ```sh
   security find-identity -v -p codesigning
   ```

   Use the full name in quotes, for example
   `Developer ID Application: Your Name (ABCDE12345)`.

## 3. Make an app-specific password

1. Go to <https://account.apple.com> and sign in.
2. Open **Sign-In and Security → App-Specific Passwords**.
3. Click **+**, name it `RustyRAR notarization`, and copy the password.
   It looks like `abcd-efgh-ijkl-mnop`.
4. Find your Team ID at
   <https://developer.apple.com/account> under **Membership details**.

## 4. Set the GitHub secrets

In the repository, open **Settings → Secrets and variables → Actions** and add
these repository secrets:

| Secret | Value |
| --- | --- |
| `MACOS_CERTIFICATE` | Base64 text of the `.p12` file from step 2 |
| `MACOS_CERTIFICATE_PASSWORD` | Password of the `.p12` file |
| `MACOS_SIGN_IDENTITY` | Full certificate name, e.g. `Developer ID Application: Your Name (ABCDE12345)` |
| `MACOS_NOTARY_APPLE_ID` | Your Apple ID email |
| `MACOS_NOTARY_TEAM_ID` | Your Apple Team ID |
| `MACOS_NOTARY_PASSWORD` | App-specific password from step 3 |

## 5. Test it

Push a new `v*` tag. The **Release** workflow signs the app and the DMG,
notarizes and staples both, and publishes the release. To retry only the macOS
build for an existing release, run the **macOS Release (manual retry)** workflow
with the tag as input.

On a Mac, you can check the result:

```sh
xcrun stapler validate RustyRAR-v0.3.24-macos-universal.dmg
spctl -a -vv -t install RustyRAR.app
```
