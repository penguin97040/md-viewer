# Security

## Reporting a vulnerability

Please report security problems privately through GitHub: open the
repository's **Security** tab and choose **Report a vulnerability**. Please
don't open a public issue for them.

Fixes go into the latest release only.

## What a markdown file can and can't do

A markdown file is plain text and can't run anything by itself, but a viewer
has to be careful with what it shows. MD Viewer treats every file as
untrusted:

- **No script.** There is no web view and no script engine. Raw HTML in a
  document is read for a fixed set of tags and anything else becomes text or
  disappears, so nothing in a document can execute. Diagrams (Mermaid) and
  maths are drawn by renderers built into the app. A document can't change
  their settings: `%%{...}%%` directives are dropped, and so are `click`
  lines in flowcharts, class diagrams and state diagrams. What they produce is
  checked against an allow-list before it is drawn, which refuses scripts,
  event attributes, external links and fonts, and external `url()` references.
- **No contact with the internet unless you agree.** Images from the web are
  held back, and a bar offers to load them for that tab, because loading one
  tells its site that you opened the file, and from where. Nothing is
  requested until you choose **Load images**. When you agree, the app fetches
  them, and this is the only network connection the app makes for a document.
  Saving a PDF fetches nothing.
  - Destinations must resolve only to public IP addresses. Every address a
    name resolves to is checked when the connection is made, and the app
    connects only to an address it checked, so changing a DNS answer
    afterwards doesn't help. Redirects are followed one at a time and checked
    each time. Private, loopback, link-local, shared, reserved and
    documentation addresses are blocked, along with IPv6 translation and
    tunnel ranges that could reach an internal IPv4 address.
  - Environment proxies are not used. No cookies or referrer are sent.
    Addresses with a user name or password are refused.
  - Only images are accepted: the response must be an image type and the
    bytes must decode as PNG, JPEG, GIF, WebP, BMP, ICO or SVG. A fetch is
    limited to 25 MB, 5 redirects and 30 seconds, and a closed document's
    fetches stop.
  - Certificates are checked against the host name using the Mozilla root list
    built into the app, not your operating system's store. A TLS-inspecting
    network, such as a company proxy with its own root certificate, isn't
    trusted, so web images fail there. Nothing else is affected.
  - Fetched images are kept in memory only, for up to an hour, and are gone
    when the app exits.
- **Links open outside.** Web (`http`, `https`) and email links open with the
  system's default app. Links to other markdown files open in a new tab.
  Nothing else is followed; other kinds of link keep their text and lose their
  target. In a PDF, links to other files are dropped.
- **Local files.** A document can show image files from your computer, as
  images, and nothing else: the file must have an image extension, be a
  regular file of at most 25 MB, and decode as an allowed image format. It
  can't reach files on other computers: on Windows, opening
  `\\server\share\...` would send that server a hash of your password. These
  paths are refused in every spelling the app knows of, on every platform. The
  exception is a share that an open document is itself on, so documents on a
  network drive still show their pictures. A symbolic link or junction that
  already exists beside the document is followed by the file system, so one
  pointing at a share would still connect.
- **SVG images** can't reach outside their file: links and embedded images
  resolve to nothing and DTDs are refused. They are drawn by a helper, a
  second copy of the app that only turns SVG into pixels, because a crafted
  file of a few hundred bytes can use up memory or crash whatever draws it.
  If that happens, only the helper ends and the picture isn't shown. There are
  at most two helpers. Each may hold 1 GB, and is killed if a picture takes
  more than 5 seconds. A document that has cost six helpers in the last two
  minutes has its SVG images refused until the first of those losses is older
  than that; reloading it then brings them back. The app checks
  the size of everything a helper sends back. A helper opens no files, shows
  no windows and makes no connections, but it isn't a sandbox: it runs with
  the same rights as the app. If no helper can be started, SVG images aren't
  shown.
- **Limits.** Files over 256 MB aren't opened. Code with a line over 8 KB
  isn't highlighted, and highlighting stops after about a second for each
  section of a document, so a crafted code block can't hang the app. Decoded
  images are capped at 400 MB each and 1 GB in all, and saving as PDF holds at
  most 512 MB of image data. Diagrams and maths have time limits (5 s and
  2 s), and each document has its own allowance of renders that overrun. SVG
  images have the limits described above.
- **One document can't take the others down.** If layout, drawing, input or
  search for a document fails with a panic, only that tab fails and shows
  "This file could not be shown. Other tabs are not affected."
- **Single-instance channel.** Later launches pass their file paths to the
  running app through a channel meant for your user account only. On Windows
  it is a named pipe that only your account may open and that refuses other
  computers. Its name can be guessed, so before sending anything a launch
  checks that the pipe belongs to your account, and opens the file in its own
  window if it doesn't. Elsewhere it is a socket with mode 0600 in a directory
  only you can enter. An administrator of the computer can always get around
  this. The channel only carries paths to open.
- **No test switches.** The environment switches used for testing exist only
  in builds made with the non-default `dev-harness` feature, not in releases.
  The one special argument in releases, `--svg-helper/`, makes the program a
  drawing helper that reads standard input and does nothing else.

## What isn't covered

- **Crashes.** A stack overflow or a failed memory allocation ends the whole
  app in Rust, so these are prevented with limits, not caught. A panic in the
  app's own interface code (the window, tabs and settings, as opposed to a
  document) also closes the app. It shows a message box on Windows and a line
  on standard error elsewhere, naming only the code location; nothing is saved
  or sent. A crafted SVG image can still crash the helper that draws it, which
  your system may record as a crash of MD Viewer although the app carries on.
  The helper asks Windows not to show a dialog for that, and other systems
  not to keep a memory dump.
- **Slow files.** Some crafted files can still take a while to open, for
  example a single paragraph of hundreds of thousands of `*` and `_` markers.
  They slow the app down but can't do harm. A large crafted file can also
  pause the app briefly as you scroll. A diagram that overruns its limit keeps
  using a CPU core until it ends, because a thread can't be stopped. Until its
  renders end, a crafted document can delay diagrams in other open documents.
  SVG images that overrun are stopped, but all documents share the two
  helpers. They take turns, so a document full of slow pictures delays each
  image in another by a picture or two, not by all of them.
- **Fonts.** Maths drawing and PDF output may read a font file already on your
  computer for characters outside the built-in fonts. Nothing in a document
  chooses which file is read.
- **Platforms.** Most of the checks above were run on Linux. The automated
  tests also run on Windows and macOS, and the app has been used on both, but
  treat the platform-specific protections (network paths, the launch channel)
  as less proven there.
