#!/usr/bin/env python3
"""Instagram Playwright sidecar fetcher for GRA.

Outputs a single UTF-8 JSON object to stdout; all diagnostics go to stderr.
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import os
import re
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterator
from urllib.parse import urlparse

from playwright.sync_api import BrowserContext, Page, Response, sync_playwright

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8")
if hasattr(sys.stderr, "reconfigure"):
    sys.stderr.reconfigure(encoding="utf-8")

BASE_DIR = Path(__file__).resolve().parent
ROOT_DIR = BASE_DIR.parent
DEFAULT_PROFILE_DIR = BASE_DIR / "browser_profile"
DEFAULT_TMP_DIR = ROOT_DIR / "tmp"

USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
    "AppleWebKit/537.36 (KHTML, like Gecko) "
    "Chrome/131.0.0.0 Safari/537.36"
)


def log(msg: str) -> None:
    print(f"[fetcher] {msg}", file=sys.stderr, flush=True)


def emit(payload: dict[str, Any]) -> None:
    print(json.dumps(payload, ensure_ascii=False), flush=True)


def is_login_or_challenge_url(url: str) -> bool:
    lower = url.lower()
    return any(
        marker in lower
        for marker in (
            "/accounts/login",
            "/challenge/",
            "/accounts/suspended",
            "/consent/",
        )
    )


@contextmanager
def acquire_profile_lock(profile_dir: Path, timeout_secs: float = 60.0) -> Iterator[None]:
    """Serialize Playwright access to a persistent browser profile across processes."""
    lock_path = profile_dir.parent / f".{profile_dir.name}.lock"
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR)
    locked = False
    deadline = time.monotonic() + timeout_secs
    try:
        if os.name == "nt":
            import msvcrt

            os.lseek(fd, 0, os.SEEK_SET)
            if os.fstat(fd).st_size == 0:
                os.write(fd, b" ")
            while True:
                try:
                    os.lseek(fd, 0, os.SEEK_SET)
                    msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
                    locked = True
                    break
                except OSError:
                    if time.monotonic() >= deadline:
                        raise TimeoutError(f"Timed out waiting for profile lock: {lock_path}")
                    time.sleep(0.25)
        else:
            import fcntl

            while True:
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    locked = True
                    break
                except BlockingIOError:
                    if time.monotonic() >= deadline:
                        raise TimeoutError(f"Timed out waiting for profile lock: {lock_path}")
                    time.sleep(0.25)
        yield
    finally:
        if locked:
            try:
                if os.name == "nt":
                    import msvcrt

                    os.lseek(fd, 0, os.SEEK_SET)
                    msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
                else:
                    import fcntl

                    fcntl.flock(fd, fcntl.LOCK_UN)
            except OSError:
                pass
        os.close(fd)


def check_session_cookies(context: BrowserContext) -> tuple[bool, str]:
    last_err: Exception | None = None
    for attempt in range(2):
        try:
            cookies = context.cookies("https://www.instagram.com")
            names = {c.get("name") for c in cookies if c.get("value")}
            if not ("sessionid" in names and "ds_user_id" in names):
                all_cookies = context.cookies()
                ig_names = {
                    c.get("name")
                    for c in all_cookies
                    if c.get("value") and "instagram.com" in str(c.get("domain", "")).lower()
                }
                names |= ig_names
            if "sessionid" in names and "ds_user_id" in names:
                return True, ""
            missing = [k for k in ("sessionid", "ds_user_id") if k not in names]
            reason = f"missing {', '.join(missing)}"
        except Exception as exc:
            last_err = exc
            reason = f"cookie read error: {exc}"
            log(f"cookie check warning (attempt {attempt + 1}): {exc}")
        if attempt == 0:
            time.sleep(0.3)
    if last_err is not None:
        return False, f"cookie read error: {last_err}"
    return False, reason


def has_session_cookie(context: BrowserContext) -> bool:
    ok, _ = check_session_cookies(context)
    return ok


def pick_best_image(candidates: Any) -> str | None:
    if not isinstance(candidates, list):
        return None
    best_url: str | None = None
    best_area = -1
    for c in candidates:
        if not isinstance(c, dict):
            continue
        url = c.get("url")
        if not isinstance(url, str) or not url:
            continue
        w = c.get("width") or 0
        h = c.get("height") or 0
        area = int(w) * int(h) if isinstance(w, (int, float)) and isinstance(h, (int, float)) else 0
        if area >= best_area:
            best_area = area
            best_url = url
    return best_url


def pick_best_video(versions: Any) -> str | None:
    if not isinstance(versions, list):
        return None
    best_url: str | None = None
    best_score = -1
    for v in versions:
        if not isinstance(v, dict):
            continue
        url = v.get("url")
        if not isinstance(url, str) or not url:
            continue
        w = v.get("width") or 0
        h = v.get("height") or 0
        score = int(w) * int(h) if isinstance(w, (int, float)) and isinstance(h, (int, float)) else 0
        if best_url is None or score > best_score:
            best_score = score
            best_url = url
    return best_url


def walk_json(obj: Any):
    """Yield every dict inside a nested JSON structure."""
    if isinstance(obj, dict):
        yield obj
        for v in obj.values():
            yield from walk_json(v)
    elif isinstance(obj, list):
        for item in obj:
            yield from walk_json(item)


def extract_count(node: dict[str, Any], *keys: str) -> int | None:
    for key in keys:
        val = node.get(key)
        if isinstance(val, int):
            return val
        if isinstance(val, dict) and isinstance(val.get("count"), int):
            return val["count"]
    return None


def parse_meta_counts(page: Page) -> dict[str, int]:
    """Extract followers/following/posts counts from meta description tags as fallback."""
    counts: dict[str, int] = {}
    for selector in ('meta[name="description"]', 'meta[property="og:description"]'):
        try:
            loc = page.locator(selector).first
            if loc.count() == 0:
                continue
            content = loc.get_attribute("content") or ""
        except Exception:
            continue
        for label, key in (("Followers", "followers"), ("Following", "following"), ("Posts", "posts")):
            m = re.search(rf"([\d.,]+)\s*([KMB]?)\s+{label}\b", content, re.IGNORECASE)
            if not m or key in counts:
                continue
            num_str = m.group(1).replace(",", "")
            suffix = m.group(2).upper()
            try:
                val = float(num_str)
            except ValueError:
                continue
            mult = {"": 1, "K": 1_000, "M": 1_000_000, "B": 1_000_000_000}.get(suffix, 1)
            counts[key] = int(round(val * mult))
        if counts:
            break
    return counts


def parse_accessibility_date(text: Any) -> int | None:
    """Parse fallback date from Instagram accessibility_caption like '... on August 04, 2026.'"""
    if not isinstance(text, str) or not text:
        return None
    m = re.search(r"\bon\s+([A-Z][a-z]+\s+\d{1,2},\s+\d{4})\b", text)
    if not m:
        return None
    try:
        dt = datetime.strptime(m.group(1), "%B %d, %Y").replace(tzinfo=timezone.utc)
        return int(dt.timestamp())
    except ValueError:
        return None


def extract_caption(node: dict[str, Any]) -> str | None:
    cap = node.get("caption")
    if isinstance(cap, dict):
        text = cap.get("text")
        if isinstance(text, str):
            return text
    if isinstance(cap, str):
        return cap
    edges = (node.get("edge_media_to_caption") or {}).get("edges")
    if isinstance(edges, list) and edges:
        first = edges[0]
        if isinstance(first, dict):
            text = (first.get("node") or {}).get("text")
            if isinstance(text, str):
                return text
    return None


def normalize_profile_candidate(node: dict[str, Any], target_username: str) -> dict[str, Any] | None:
    uname = node.get("username")
    if not isinstance(uname, str) or uname.lower() != target_username.lower():
        return None

    uid = node.get("pk") or node.get("id") or node.get("fbid")
    followers = extract_count(node, "follower_count", "edge_followed_by")
    following = extract_count(node, "following_count", "edge_follow")

    # Ensure this looks like a full profile object rather than a minimal post owner stub.
    has_profile_fields = (
        followers is not None
        or following is not None
        or "biography" in node
        or "is_private" in node
        or "media_count" in node
        or "all_media_count" in node
        or "edge_owner_to_timeline_media" in node
    )
    if not uid or not has_profile_fields:
        return None

    posts_count = extract_count(node, "media_count", "all_media_count", "edge_owner_to_timeline_media")
    full_name = node.get("full_name")
    if not isinstance(full_name, str):
        full_name = ""

    return {
        "id": str(uid),
        "username": uname,
        "full_name": full_name,
        "is_private": bool(node.get("is_private", False)),
        "followers": followers if followers is not None else 0,
        "following": following if following is not None else 0,
        "posts": posts_count if posts_count is not None else 0,
    }


def merge_profile(current: dict[str, Any] | None, candidate: dict[str, Any]) -> dict[str, Any]:
    if current is None:
        return candidate
    merged = dict(current)
    for k, v in candidate.items():
        if k in ("followers", "following", "posts"):
            if (merged.get(k) or 0) == 0 and v:
                merged[k] = v
        elif not merged.get(k) and v:
            merged[k] = v
    return merged


def normalize_post_item(node: dict[str, Any], target_username: str) -> dict[str, Any] | None:
    # Support both v1/GraphQL XDT media items and legacy edge_owner_to_timeline_media nodes.
    shortcode = node.get("code") or node.get("shortcode")
    if not isinstance(shortcode, str) or not shortcode:
        return None

    # Ignore story items if they share a shape (stories usually have expiring_at and no permalink).
    if "expiring_at" in node and "taken_at" in node and "carousel_media" not in node and "caption" not in node:
        return None

    # If owner/user is present and clearly belongs to a different profile (e.g. suggested posts),
    # keep only when matching target_username unless coauthored/unknown.
    user_obj = node.get("user") or node.get("owner")
    if isinstance(user_obj, dict):
        owner_uname = user_obj.get("username")
        if isinstance(owner_uname, str) and owner_uname and owner_uname.lower() != target_username.lower():
            coauthors = node.get("coauthor_producers") or []
            is_coauthor = any(
                isinstance(c, dict) and str(c.get("username", "")).lower() == target_username.lower()
                for c in coauthors
            )
            if not is_coauthor:
                return None

    pid = str(node.get("pk") or node.get("id") or shortcode)
    ts = node.get("taken_at") or node.get("taken_at_timestamp")
    if not isinstance(ts, int):
        ts = parse_accessibility_date(node.get("accessibility_caption"))

    media_type = node.get("media_type")
    typename = str(node.get("__typename") or "")
    is_video = bool(node.get("is_video", False)) or media_type == 2 or "Video" in typename

    carousel_entries: list[dict[str, Any]] = []
    media_urls: list[str] = []

    raw_carousel = node.get("carousel_media")
    if not isinstance(raw_carousel, list):
        edges = (node.get("edge_sidecar_to_children") or {}).get("edges")
        if isinstance(edges, list):
            raw_carousel = [e.get("node") for e in edges if isinstance(e, dict) and isinstance(e.get("node"), dict)]

    if isinstance(raw_carousel, list) and raw_carousel:
        for idx, child in enumerate(raw_carousel):
            if not isinstance(child, dict):
                continue
            c_is_video = bool(child.get("is_video", False)) or child.get("media_type") == 2
            v_url = pick_best_video(child.get("video_versions")) or (
                child.get("video_url") if isinstance(child.get("video_url"), str) else None
            )
            i_url = (
                pick_best_image((child.get("image_versions2") or {}).get("candidates"))
                or (child.get("display_url") if isinstance(child.get("display_url"), str) else None)
                or (child.get("display_uri") if isinstance(child.get("display_uri"), str) else None)
            )
            chosen_url = v_url if (c_is_video and v_url) else (i_url or v_url)
            if chosen_url:
                media_urls.append(chosen_url)
            carousel_entries.append(
                {
                    "index": idx,
                    "is_video": bool(c_is_video or (v_url and not i_url)),
                    "image_url": i_url,
                    "video_url": v_url,
                }
            )
    else:
        v_url = pick_best_video(node.get("video_versions")) or (
            node.get("video_url") if isinstance(node.get("video_url"), str) else None
        )
        i_url = (
            pick_best_image((node.get("image_versions2") or {}).get("candidates"))
            or (node.get("display_url") if isinstance(node.get("display_url"), str) else None)
            or (node.get("display_uri") if isinstance(node.get("display_uri"), str) else None)
        )
        if is_video and v_url:
            media_urls.append(v_url)
        elif i_url:
            media_urls.append(i_url)
        elif v_url:
            media_urls.append(v_url)

    if not media_urls and not carousel_entries:
        # Must at least have media or be a valid timeline node; otherwise skip minimal stubs.
        if ts is None:
            return None

    like_count = extract_count(node, "like_count", "edge_liked_by", "edge_media_preview_like")
    comment_count = extract_count(node, "comment_count", "edge_media_to_comment", "edge_media_preview_comment")
    view_count = extract_count(node, "view_count", "video_view_count")
    play_count = extract_count(node, "play_count")

    product_type = node.get("product_type")
    if product_type == "clips":
        permalink = f"https://www.instagram.com/reel/{shortcode}/"
    else:
        permalink = f"https://www.instagram.com/p/{shortcode}/"

    single_video_url = None
    single_image_url = None
    if not carousel_entries:
        single_video_url = pick_best_video(node.get("video_versions")) or (
            node.get("video_url") if isinstance(node.get("video_url"), str) else None
        )
        single_image_url = (
            pick_best_image((node.get("image_versions2") or {}).get("candidates"))
            or (node.get("display_url") if isinstance(node.get("display_url"), str) else None)
            or (node.get("display_uri") if isinstance(node.get("display_uri"), str) else None)
        )

    return {
        "id": pid,
        "shortcode": shortcode,
        "is_video": bool(is_video),
        "caption": extract_caption(node),
        "timestamp": ts,
        "permalink": permalink,
        "media_urls": media_urls,
        "local_files": [],
        "like_count": like_count,
        "comment_count": comment_count,
        "view_count": view_count,
        "play_count": play_count,
        "product_type": product_type if isinstance(product_type, str) else None,
        "image_url": single_image_url,
        "video_url": single_video_url,
        "carousel": carousel_entries,
    }


def normalize_story_item(node: dict[str, Any], target_username: str) -> dict[str, Any] | None:
    if not isinstance(node, dict):
        return None
    if "expiring_at" not in node and "story_cta" not in node and "reel_type" not in node:
        # Must look like a story item (has expiring_at or comes from reels_media).
        if "image_versions2" not in node and "video_versions" not in node:
            return None
    sid = node.get("pk") or node.get("id")
    if not sid:
        return None
    sid_str = str(sid).split("_")[0]
    code = node.get("code") if isinstance(node.get("code"), str) else None
    ts = node.get("taken_at") if isinstance(node.get("taken_at"), int) else None
    exp = node.get("expiring_at") if isinstance(node.get("expiring_at"), int) else None
    v_url = pick_best_video(node.get("video_versions")) or (
        node.get("video_url") if isinstance(node.get("video_url"), str) else None
    )
    i_url = pick_best_image((node.get("image_versions2") or {}).get("candidates")) or (
        node.get("display_url") if isinstance(node.get("display_url"), str) else None
    )
    if not v_url and not i_url:
        return None
    is_video = bool(node.get("media_type") == 2 or (v_url and not i_url))
    return {
        "id": sid_str,
        "code": code,
        "url": f"https://www.instagram.com/stories/{target_username}/{sid_str}/",
        "is_video": is_video,
        "timestamp": ts,
        "expiring_at": exp,
        "caption": extract_caption(node),
        "image_url": i_url,
        "video_url": v_url,
        "media_url": v_url if (is_video and v_url) else (i_url or v_url),
        "local_file": None,
    }


def extract_stories_from_payload(payload: Any, target_username: str, target_user_id: str | None) -> list[dict[str, Any]]:
    found: dict[str, dict[str, Any]] = {}

    def ingest_reel(reel: dict[str, Any]) -> None:
        reel_user = reel.get("user") or {}
        uname = reel_user.get("username") if isinstance(reel_user, dict) else None
        uid = str(reel_user.get("pk") or reel_user.get("id") or reel.get("id") or "")
        if uname and uname.lower() != target_username.lower():
            return
        if target_user_id and uid and uid != target_user_id and not uname:
            return
        items = reel.get("items")
        if not isinstance(items, list):
            return
        for it in items:
            norm = normalize_story_item(it, target_username)
            if norm:
                found[norm["id"]] = norm

    for d in walk_json(payload):
        if isinstance(d.get("items"), list) and (
            "reel_type" in d or "expiring_at" in d or "latest_reel_media" in d or "seen" in d
        ):
            ingest_reel(d)
        reels_media = d.get("reels_media") or d.get("xdt_api__v1__feed__reels_media", {}).get("reels_media")
        if isinstance(reels_media, list):
            for r in reels_media:
                if isinstance(r, dict):
                    ingest_reel(r)
        reels = d.get("reels")
        if isinstance(reels, dict):
            for r in reels.values():
                if isinstance(r, dict):
                    ingest_reel(r)
    return list(found.values())


class Collector:
    def __init__(self, username: str) -> None:
        self.username = username
        self.profile: dict[str, Any] | None = None
        self.posts: dict[str, dict[str, Any]] = {}
        self.stories: dict[str, dict[str, Any]] = {}
        self.login_required = False
        self.not_found = False

    def ingest_json(self, data: Any, collect_stories: bool = False) -> None:
        if isinstance(data, dict):
            if data.get("require_login") is True:
                self.login_required = True
            msg = str(data.get("message", "")).lower()
            if "login_required" in msg or "challenge_required" in msg:
                self.login_required = True

        for d in walk_json(data):
            prof = normalize_profile_candidate(d, self.username)
            if prof:
                self.profile = merge_profile(self.profile, prof)

            # Check timeline edges or items arrays inside GraphQL/REST payloads.
            timeline = d.get("edge_owner_to_timeline_media")
            if isinstance(timeline, dict) and isinstance(timeline.get("edges"), list):
                for edge in timeline["edges"]:
                    if isinstance(edge, dict) and isinstance(edge.get("node"), dict):
                        post = normalize_post_item(edge["node"], self.username)
                        if post:
                            self._merge_post(post)

            for key in (
                "xdt_api__v1__feed__user_timeline_graphql_connection",
                "xdt_api__v1__clips__user_connection_v2",
                "polaris_ordered_timeline_connection",
            ):
                conn = d.get(key)
                if isinstance(conn, dict) and isinstance(conn.get("edges"), list):
                    for edge in conn["edges"]:
                        if isinstance(edge, dict) and isinstance(edge.get("node"), dict):
                            node = edge["node"]
                            if isinstance(node.get("media"), dict):
                                node = node["media"]
                            post = normalize_post_item(node, self.username)
                            if post:
                                self._merge_post(post)

            # Generic edges/items that directly represent posts
            if isinstance(d.get("items"), list) and "reel_type" not in d and "latest_reel_media" not in d:
                for it in d["items"]:
                    if isinstance(it, dict):
                        post = normalize_post_item(it, self.username)
                        if post:
                            self._merge_post(post)

            # Individual media node directly
            if ("code" in d or "shortcode" in d) and (
                "image_versions2" in d or "display_url" in d or "display_uri" in d or "carousel_media" in d
            ):
                post = normalize_post_item(d, self.username)
                if post:
                    self._merge_post(post)

        if collect_stories:
            uid = self.profile["id"] if self.profile else None
            for s in extract_stories_from_payload(data, self.username, uid):
                self.stories[s["id"]] = s

    def _merge_post(self, post: dict[str, Any]) -> None:
        sc = post["shortcode"]
        existing = self.posts.get(sc)
        if existing is None:
            self.posts[sc] = post
            return
        # Prefer richer payload (with caption, timestamp, media_urls, carousel).
        if not existing.get("media_urls") and post.get("media_urls"):
            existing["media_urls"] = post["media_urls"]
        if not existing.get("carousel") and post.get("carousel"):
            existing["carousel"] = post["carousel"]
        for k in ("caption", "timestamp", "like_count", "comment_count", "view_count", "play_count", "image_url", "video_url"):
            if existing.get(k) is None and post.get(k) is not None:
                existing[k] = post[k]

    def ingest_html_scripts(self, page: Page, collect_stories: bool = False) -> None:
        try:
            scripts = page.eval_on_selector_all(
                'script[type="application/json"]',
                "els => els.map(e => e.textContent || '')",
            )
        except Exception as exc:
            log(f"script extraction warning: {exc}")
            return
        for raw in scripts:
            if not raw or len(raw) < 20:
                continue
            try:
                parsed = json.loads(raw)
            except Exception:
                continue
            self.ingest_json(parsed, collect_stories=collect_stories)


def attach_network_listener(page: Page, collector: Collector, collect_stories_flag: list[bool]) -> None:
    def on_response(resp: Response) -> None:
        url = resp.url
        if not any(part in url for part in ("/graphql", "/api/v1/")):
            return
        ct = (resp.headers.get("content-type") or "").lower()
        if "json" not in ct and "javascript" not in ct and "text/plain" not in ct:
            return
        try:
            text = resp.text()
        except Exception:
            return
        if not text:
            return
        if text.startswith("for (;;);"):
            text = text[len("for (;;);") :]
        try:
            data = json.loads(text)
        except Exception:
            return
        collector.ingest_json(data, collect_stories=collect_stories_flag[0])

    page.on("response", on_response)


def run_login(profile_dir: Path) -> int:
    profile_dir.mkdir(parents=True, exist_ok=True)
    log(f"Opening Chromium for manual login. Profile dir: {profile_dir}")
    log("Please log in with your SECONDARY Instagram account, then close the browser window or press Ctrl+C.")
    with sync_playwright() as p:
        context = p.chromium.launch_persistent_context(
            user_data_dir=str(profile_dir),
            headless=False,
            viewport={"width": 1280, "height": 900},
            locale="en-US",
        )
        page = context.pages[0] if context.pages else context.new_page()
        page.goto("https://www.instagram.com/accounts/login/", wait_until="domcontentloaded")
        try:
            while True:
                if not context.pages:
                    break
                if has_session_cookie(context):
                    log("Detected active Instagram session cookies (sessionid + ds_user_id).")
                time.sleep(2)
        except KeyboardInterrupt:
            pass
        finally:
            try:
                context.close()
            except Exception:
                pass
    log("Login browser closed. Session saved.")
    return 0


def run_download_url(profile_dir: Path, url: str, out_path: Path) -> int:
    profile_dir.mkdir(parents=True, exist_ok=True)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with acquire_profile_lock(profile_dir), sync_playwright() as p:
        context = p.chromium.launch_persistent_context(
            user_data_dir=str(profile_dir),
            headless=True,
            user_agent=USER_AGENT,
        )
        try:
            resp = context.request.get(
                url,
                headers={"Referer": "https://www.instagram.com/"},
                timeout=60_000,
            )
            if not resp.ok:
                emit({"status": "error", "message": f"HTTP {resp.status} downloading media"})
                return 1
            data = resp.body()
            out_path.write_bytes(data)
            emit({"status": "ok", "file": str(out_path), "bytes": len(data)})
            return 0
        except Exception as exc:
            emit({"status": "error", "message": str(exc)})
            return 1
        finally:
            context.close()


def fetch_account(
    username: str,
    limit: int,
    profile_dir: Path,
    skip_stories: bool,
    download_media: bool,
    tmp_dir: Path,
) -> dict[str, Any]:
    profile_dir.mkdir(parents=True, exist_ok=True)
    collector = Collector(username)
    collect_stories_flag = [False]
    warning: str | None = None

    with acquire_profile_lock(profile_dir), sync_playwright() as p:
        context = p.chromium.launch_persistent_context(
            user_data_dir=str(profile_dir),
            headless=True,
            viewport={"width": 1280, "height": 900},
            user_agent=USER_AGENT,
            locale="en-US",
        )
        try:
            page = context.pages[0] if context.pages else context.new_page()
            attach_network_listener(page, collector, collect_stories_flag)

            target_url = f"https://www.instagram.com/{username}/"
            log(f"Navigating to {target_url}")
            page.goto(target_url, wait_until="domcontentloaded", timeout=45_000)
            try:
                page.wait_for_load_state("networkidle", timeout=15_000)
            except Exception:
                pass

            if is_login_or_challenge_url(page.url):
                return {
                    "status": "session_expired",
                    "username": username,
                    "message": f"Redirected to login or challenge page ({page.url})",
                }

            collector.ingest_html_scripts(page, collect_stories=False)

            # Also check for Instagram "Sorry, this page isn't available."
            try:
                body_text = page.inner_text("body")
            except Exception:
                body_text = ""

            if (
                collector.profile is None
                and ("sorry, this page isn't available" in body_text.lower() or "trang này hiện không khả dụng" in body_text.lower())
            ):
                return {
                    "status": "error",
                    "username": username,
                    "message": f"Profile @{username} not found or unavailable",
                }

            # Scroll to load additional posts if limit > currently captured posts
            is_private = bool(collector.profile and collector.profile.get("is_private"))
            if limit > 1 and len(collector.posts) < limit and not (is_private and len(collector.posts) == 0):
                for _ in range(3):
                    if len(collector.posts) >= limit:
                        break
                    prev_count = len(collector.posts)
                    try:
                        page.evaluate("window.scrollBy(0, document.body.scrollHeight)")
                        page.wait_for_timeout(2000)
                        try:
                            page.wait_for_load_state("networkidle", timeout=5000)
                        except Exception:
                            pass
                    except Exception:
                        break
                    if len(collector.posts) == prev_count:
                        break

            # Fallback: try authenticated web_profile_info inside page context if profile still missing
            if collector.profile is None:
                try:
                    raw_profile = page.evaluate(
                        """async (uname) => {
                            const r = await fetch(`/api/v1/users/web_profile_info/?username=${encodeURIComponent(uname)}`, {
                                headers: { 'X-IG-App-ID': '936619743392459', 'X-Requested-With': 'XMLHttpRequest' }
                            });
                            if (!r.ok) return { _http_status: r.status };
                            return await r.json();
                        }""",
                        username,
                    )
                    if isinstance(raw_profile, dict):
                        collector.ingest_json(raw_profile, collect_stories=False)
                except Exception as exc:
                    log(f"in-page profile fallback error: {exc}")

            if collector.login_required and collector.profile is None:
                return {
                    "status": "session_expired",
                    "username": username,
                    "message": "Instagram requires login or session refresh",
                }

            if collector.profile is None:
                return {
                    "status": "error",
                    "username": username,
                    "message": f"Could not extract profile data for @{username} (check login session)",
                }

            # Fill missing profile counters (e.g. logged-out mode leaves all_media_count=null)
            if not collector.profile.get("posts") or not collector.profile.get("followers"):
                meta_counts = parse_meta_counts(page)
                for key in ("followers", "following", "posts"):
                    if not collector.profile.get(key) and meta_counts.get(key):
                        collector.profile[key] = meta_counts[key]
            if not collector.profile.get("posts") and collector.posts:
                collector.profile["posts"] = len(collector.posts)

            # Fetch stories in isolation if requested and session is logged in
            if not skip_stories and not collector.profile.get("is_private", False):
                logged_in, cookie_reason = check_session_cookies(context)
                if not logged_in:
                    warning = f"stories skipped: browser_profile is not logged in ({cookie_reason})"
                else:
                    try:
                        collect_stories_flag[0] = True
                        story_url = f"https://www.instagram.com/stories/{username}/"
                        log(f"Checking stories at {story_url}")
                        page.goto(story_url, wait_until="domcontentloaded", timeout=30_000)
                        try:
                            page.wait_for_load_state("networkidle", timeout=10_000)
                        except Exception:
                            pass
                        if is_login_or_challenge_url(page.url):
                            warning = "stories unavailable: redirected to login/challenge"
                        else:
                            collector.ingest_html_scripts(page, collect_stories=True)
                            # If Instagram shows a "View story" gate button, click it to trigger reel fetch
                            if not collector.stories and f"/stories/{username.lower()}" in page.url.lower():
                                try:
                                    btn = page.locator("button:has-text('View story'), div[role='button']:has-text('View story')").first
                                    if btn.count() > 0:
                                        btn.click(timeout=3000)
                                        page.wait_for_timeout(2000)
                                        collector.ingest_html_scripts(page, collect_stories=True)
                                except Exception:
                                    pass
                    except Exception as exc:
                        warning = f"stories unavailable: {exc}"
                        log(warning)

            posts_list = sorted(
                collector.posts.values(),
                key=lambda p: p.get("timestamp") or 0,
                reverse=True,
            )[:limit]

            stories_list = sorted(
                collector.stories.values(),
                key=lambda s: s.get("timestamp") or 0,
            )

            if download_media:
                tmp_dir.mkdir(parents=True, exist_ok=True)
                for post in posts_list:
                    local_paths: list[str] = []
                    for idx, murl in enumerate(post.get("media_urls", [])):
                        ext = ".mp4" if ".mp4" in urlparse(murl).path.lower() else ".jpg"
                        dest = tmp_dir / f"{post['shortcode']}_{idx}{ext}"
                        try:
                            resp = context.request.get(
                                murl,
                                headers={"Referer": "https://www.instagram.com/"},
                                timeout=45_000,
                            )
                            if resp.ok:
                                dest.write_bytes(resp.body())
                                local_paths.append(str(dest))
                        except Exception as exc:
                            log(f"media download failed for {murl}: {exc}")
                    post["local_files"] = local_paths

            return {
                "status": "ok",
                "profile": collector.profile,
                "posts": posts_list,
                "stories": stories_list,
                "warning": warning,
            }
        finally:
            context.close()


def main() -> int:
    parser = argparse.ArgumentParser(description="Instagram Playwright fetcher for GRA")
    parser.add_argument("--username", help="Target Instagram username (without @)")
    parser.add_argument("--limit", type=int, default=24, help="Max recent posts to return")
    parser.add_argument("--login", action="store_true", help="Open interactive Chromium to log in")
    parser.add_argument("--skip-stories", action="store_true", help="Skip checking stories")
    parser.add_argument("--download-media", action="store_true", help="Download post media into tmp/")
    parser.add_argument("--download-url", help="Download a single media URL using Playwright session")
    parser.add_argument("--out", help="Output file path for --download-url")
    parser.add_argument(
        "--profile-dir",
        default=str(DEFAULT_PROFILE_DIR),
        help="Chromium persistent user-data-dir",
    )
    parser.add_argument(
        "--tmp-dir",
        default=str(DEFAULT_TMP_DIR),
        help="Temporary directory for downloaded media",
    )
    args = parser.parse_args()

    profile_dir = Path(args.profile_dir)
    tmp_dir = Path(args.tmp_dir)

    if args.login:
        return run_login(profile_dir)

    if args.download_url:
        if not args.out:
            emit({"status": "error", "message": "--out is required with --download-url"})
            return 1
        return run_download_url(profile_dir, args.download_url, Path(args.out))

    if not args.username:
        emit({"status": "error", "username": "", "message": "--username is required"})
        return 1

    username = args.username.strip().lstrip("@").lower()
    if not re.fullmatch(r"[a-z0-9._]{1,30}", username):
        emit({"status": "error", "username": username, "message": f"Invalid username: {username}"})
        return 1

    try:
        result = fetch_account(
            username=username,
            limit=max(1, args.limit),
            profile_dir=profile_dir,
            skip_stories=args.skip_stories,
            download_media=args.download_media,
            tmp_dir=tmp_dir,
        )
        emit(result)
        return 0
    except Exception as exc:
        log(f"Unhandled error for @{username}: {exc}")
        emit(
            {
                "status": "error",
                "username": username,
                "message": str(exc),
            }
        )
        return 0


if __name__ == "__main__":
    raise SystemExit(main())
