//! Code for handling MediaWiki extension tags.
//!
//! Because Wikitext uses an HTML whitelist which can never really be updated
//! (because this would change the rendering of old Wikitext documents that
//! expects those character sequences to be treated as plain text, although this
//! does not stop WMF developers from constantly making incompatible changes to
//! Wikitext that require rolling updates of every article using lints and
//! automation, lol fml), extension tags are the only way to emit all sorts of
//! useful HTML tags like `<figure>`, `<svg>`, `<math>`, etc. And because
//! extension tags *can* emit such useful HTML, their outputs cannot ever be
//! sent to a Wikitext parser or they will be mangled. Instead, strip markers
//! must be used to smuggle extension tag content through the parser to the
//! final HTML document.
//!
//! Unfortunately, because Wikitext is truly the recurrent laryngeal nerve of
//! text formats, it is not so simple to just have all extension tags emit HTML
//! that will be injected into the output and call it a day, because there are
//! a bunch of stupid edge cases that must also be handled.
//!
//! ## Stupid edge case #1: The graf wrapping algorithm
//!
//! The insane Wikitext algorithm for wrapping phrasing content into HTML
//! paragraphs relies on being able to know whether a line of Wikitext contains
//! certain HTML elements. This means that extension tags that return HTML (vs.
//! `<nowiki>`, which even more stupidly remains as a strip marker and so
//! triggers the graf emitter to think a line has content on it even if it does
//! not) need to be unstripped and tokenised at the output time.
//!
//! ## Stupid edge case #2: Extension tags inside extension tags
//!
//! This causes strip markers to appear inside strip markers, which means that
//! strip markers have to be recursively unstripped, which also means that they
//! have to guard against circular references and other situations which could
//! cause resource bombs.
//!
//! ## Stupid edge case #3: The `#tag` parser function
//!
//! Unfortunately, there are actually two ways to use extension tags. One way
//! is the normal way of writing a some XML-like tag in the source before and
//! then stepping away to wash your hands. The other way is the `#tag` parser
//! function.
//!
//! The best reason to use `#tag` (probably) is that it allows the evaluation of
//! Wikitext in places where it would otherwise not be allowed. For example,
//! `<pre>{{Foo}}</pre>` would emit `{{Foo}}`, but maybe you want the expansion
//! of 'Template:Foo'. `{{#tag:pre|{{Foo}}}}` will do that for you. (This
//! could’ve been stated plainly in the documentation, but different choices
//! were made, so I got to waste a bunch of time reading impenetrable jarson
//! about the unrelated and irrelevant concept of a “pre-save transform”.) This
//! means that extension tags that do not actually support Wikitext when written
//! as XML still have to deal with things like strip markers anyway.
//!
//! ## Stupid edge case #3(b): Wikitext and XML attributes aren’t syntactically
//!    compatible
//!
//! The Wikitext template argument syntax is almost but not *actually*
//! compatible with XML attributes. This means extra work has to be done to fix
//! attribute values when authors inevitably write
//! `{{#tag:foo||key="value"}}` when they actually meant `key=value`. (And
//! `key=multiple words` is a valid *single* argument in template syntax, unlike
//! XML.)
//!
//! ## Stupid edge case #3(c): Scripts can also use `#tag`
//!
//! Some scripts expect to be able to use `#tag` and get back some value that
//! they can cache globally and reuse (particularly `<templatestyles>`). Because
//! wiki.rs caches modules themselves across multiple page loads for performance
//! reasons, it is not good enough to return a normal strip marker because those
//! are only valid for a single page render.
//!
//! ## Stupid edge case #4: `<nowiki>`
//!
//! Inside `<nowiki>`, *most* Wikitext rules stop applying, but not all of them.
//! The special Wikitext HTML entity rules still apply, so valid HTML entities
//! are left alone whilst invalid ones get their ampersands entity-encoded. `<`
//! and `>` and `-{` and `}-` are all explicitly entity-encoded.
//!
//! But wait! Unlike any other extension tag, scripts can call to `mw.text` to
//! replace the strip markers for `<nowiki>` elements with *either* the raw text
//! from the `<nowiki>` body *or* the processed text without the invalid-entity
//! handling but *with* the explicit encodings of `< > -{ }-`. So now this one
//! extension tag requires special handling mechanics. It also cannot be eagerly
//! evaluated because the transformations are not reversible:
//! `<nowiki>&lt;<</nowiki>`, after processing, is `&lt;&lt;`.
//!
//! ## Stupid edge case #5: `<pre>`
//!
//! `<pre>` is an extension tag. It is also an HTML tag. As a result, it is an
//! extension tag which emits *itself*, but when it is emitting itself, it is
//! emitting an HTML tag, and not an extension tag. This means that it *cannot*
//! be emitted in a way that causes its output to *ever* be passed through the
//! preprocessor or treated as containing extension tags.
//!
//! Rather than simply adding an attribute to allow Wikitext to be parsed inside
//! a `<pre>` (though this did eventually finally happen, in 2026, because
//! Parsoid was broken), someone once figured out that it is possible to defeat
//! the preprocessor and get it to emit a raw HTML `<pre>` by breaking it with
//! an empty inclusion control tag immediately after the tag name, like
//! `<pre<includeonly/>`, and so now this is a hack that must be allowed for
//! forever. So that’s nice.
//!
//! `<pre>` is also like `<nowiki>`, except it is not `<nowiki>` and encodes
//! only `<` and `>`, not `-{` or `}-`, so things can’t be HTML, but they can be
//! translated. Sure, why not.

use super::{
    Error, ExpandMode, LinkKind, LinkKindOptions, PluginResult, PluginState, State, StripMarker,
    document::{Document, DocumentSink, ParseFully, ParseHalf},
    eval_plugin,
    globals::Outline,
    image, preprocess_frame,
    stack::{IndexedArgs, KeyCacheKvs, Kv, StackFrame},
    surrogate::Surrogate as _,
    tags::{ExternalLinkKind, InternalLinkKind},
    transform::{
        Accumulator, AttributeFilter, OutlineGenerator, ReplaceText, ReplaceTextDictionary, Sink,
    },
};
use core::{fmt::Write as _, num::NonZeroU16, ops::Range};
use either::Either;
use icu_locale::Locale;
use indexmap::IndexMap;
use libmisc::CowExt as _;
use libphp_rs::strtr;
use libwikitext_common::{
    AnchorEncodeMode, bcp47_to_lang,
    config::{GalleryCaptionLength, GalleryOptions},
    db::DatabaseProvider,
    decode_html, escape, escape_all, escape_id, escape_id_url, escape_no_wiki, lang_to_bcp47,
    normalize_whitespace,
    title::{Namespace, Title},
};
use libwikitext_convert::Converter;
use libwikitext_parse::{Argument, FileMap, Span, Spanned, Token, strip};
use numerals::roman::Roman;
use regex::{Regex, RegexBuilder};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

/// A trait for plugins to add new extension tags.
pub trait PluginExtensionTag {
    /// Invokes the new extension tag.
    ///
    /// # Errors
    ///
    /// * the parser call fails
    fn call(
        &self,
        out: &mut String,
        state: &mut PluginState<'_, '_, '_, '_>,
        args: PluginTagArgs<'_, '_, '_>,
    ) -> PluginResult<OutputMode>;
}

/// An opaque arguments object for plugin calls.
pub struct PluginTagArgs<'args, 'call, 'sp>(&'call ExtensionTag<'args, 'call, 'sp>);

impl PluginTagArgs<'_, '_, '_> {
    /// Gets the raw body text of the tag.
    #[inline]
    #[must_use]
    pub fn body(&self) -> Option<&str> {
        self.0.body
    }

    /// Evaluates `text` as a Wikitext document, returning the rendered Wikitext
    /// as an HTML string.
    ///
    /// If `unstrip` is false, this is roughly equivalent to `recursiveTagParse`
    /// except that links are not `<!-- LINK -->` comments.
    ///
    /// If `unstrip` is true, this is equivalent to `recursiveTagParseFully`.
    ///
    /// # Errors
    ///
    /// * parsing or rendering fails
    #[inline]
    pub fn eval(
        &self,
        state: &mut PluginState<'_, '_, '_, '_>,
        text: &str,
        fully_parse: bool,
    ) -> PluginResult<String> {
        eval_string(state.0, self.0.sp, text, fully_parse).map_err(Into::into)
    }

    /// A convenience function for evaluating the body as a Wikitext document
    /// fragment.
    ///
    /// # Errors
    ///
    /// * parsing or rendering fails
    #[inline]
    pub fn eval_body(&self, state: &mut PluginState<'_, '_, '_, '_>) -> PluginResult<String> {
        self.eval(state, self.0.body(), false)
    }

    /// Evaluates the extension tag attribute with the given `key`.
    ///
    /// The returned value will include any leading and trailing whitespace
    /// present in the original text.
    ///
    /// # Errors
    ///
    /// * parsing or rendering fails
    #[inline]
    pub fn get(
        &self,
        state: &mut PluginState<'_, '_, '_, '_>,
        key: &str,
    ) -> PluginResult<Option<Cow<'_, str>>> {
        self.0.get(state.0, key).map_err(Into::into)
    }

    /// Iterates over all attributes of the extension tag.
    ///
    /// The returned values will include any leading and trailing whitespace
    /// present in the original text.
    ///
    /// # Errors
    ///
    /// * parsing or rendering fails
    #[inline]
    pub fn iter(
        &self,
        state: &mut PluginState<'_, '_, '_, '_>,
    ) -> impl Iterator<Item = PluginResult<(Cow<'_, str>, Option<Cow<'_, str>>)>> {
        self.0.iter().map(|kv| {
            let name = kv.name(state.0, self.0.sp)?;
            let value = kv.value(state.0, self.0.sp)?;
            Ok(if let Some(name) = name {
                (name, Some(value))
            } else {
                (value, None)
            })
        })
    }

    /// Gets the name of the extension tag.
    #[inline]
    #[must_use]
    pub fn tag_name(&self) -> &str {
        self.0.callee
    }
}

/// The result type for an extension tag function.
type Result<T = OutputMode, E = Error> = super::Result<T, E>;

/// A helper struct for passing arguments required by all extension tags.
struct ExtensionTag<'args, 'call, 'sp> {
    /// The attributes of the extension tag.
    arguments: IndexedArgs<'args, 'call, 'sp>,
    /// The raw body text of the extension tag, if one existed in the source
    /// text.
    body: Option<&'call str>,
    /// If true, the extension tag is actually a `{{#tag}}` call.
    from_parser_fn: bool,
}

impl<'args, 'call, 'sp> core::ops::Deref for ExtensionTag<'args, 'call, 'sp> {
    type Target = IndexedArgs<'args, 'call, 'sp>;

    fn deref(&self) -> &Self::Target {
        &self.arguments
    }
}

impl ExtensionTag<'_, '_, '_> {
    /// Returns the unevaluated body of the tag as a string.
    #[inline]
    pub fn body(&self) -> &str {
        self.body.unwrap_or("")
    }

    /// Evaluates the body of the tag.
    #[inline]
    pub fn eval_body(&self, state: &mut State<'_, '_, '_>) -> Result<String> {
        eval_string(state, self.sp, self.body(), false)
    }

    /// Returns the body of the tag as a token tree.
    pub fn parse_body(
        &self,
        state: &mut State<'_, '_, '_>,
    ) -> Result<(StackFrame<'_>, Vec<Spanned<Token>>)> {
        let sp = self.sp.clone_with_source(FileMap::new(self.body()));
        state
            .statics
            .parser
            .parse(&sp.source)
            .map(|tree| (sp, tree))
            .map_err(Into::into)
    }
}

/// The parts required to render a `<gallery>` body.
#[derive(Debug)]
struct GalleryBody<'a> {
    /// An optional caption for the gallery.
    caption: Option<Cow<'a, str>>,
    /// Rendering options.
    options: GalleryOptions,
    /// If true, shows the filename of the associated image in an image caption.
    show_filename: bool,
}

impl GalleryBody<'_> {
    /// Creates a new `GalleryBody` with the given default `options`.
    fn new(options: GalleryOptions) -> Self {
        Self {
            caption: <_>::default(),
            options,
            show_filename: <_>::default(),
        }
    }
}

/// The `<gallery>` extension tag.
fn gallery(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    let (start_tag, body) = parse_gallery_tag(state, arguments)?;
    writeln!(out, "{start_tag}")?;

    if let Some(value) = body.caption {
        let caption = eval_string(state, arguments.sp, &value, false)?;
        // TODO: It is clear that MW is normalising whitespace. It is
        // not clear where.
        let caption = normalize_whitespace::<true>(
            &caption,
            |c| c.is_ascii_whitespace(),
            |c| c.is_ascii_whitespace(),
        );
        writeln!(out, "\t<li class=\"gallerycaption\">{caption}</li>")?;
    }

    for image in arguments.body().lines() {
        let split_at = image.find('|');
        let (target, rest) = split_at.map_or((image, ""), |pos| image.split_at(pos));

        let target = percent_encoding::percent_decode_str(target).decode_utf8_lossy();
        let Ok(title) = Title::new(state.statics.db.config(), &target, Some(Namespace::FILE))
        else {
            continue;
        };

        let args = preprocess_frame(state, arguments.sp, rest, ExpandMode::Normal)?;
        let sp = arguments.sp.clone_with_source(FileMap::new(&args));
        let args = state.statics.parser.parse_gallery_media(&sp.source)?;

        let mut options = image::media_options(state, &sp, title, &args, true)?;

        if (options.width.is_none()
            || !options
                .target
                .title()
                .is_some_and(|title| title.exists(&state.statics.db)))
            && !body.options.mode.is_packed()
        {
            options.width = Some(body.options.width);
        }

        if options.height.is_none() {
            options.height = Some(body.options.height);
        }

        if body.options.mode.is_packed() {
            options.scale = Some(15);
        }

        writeln!(out, "\t\t<li class=\"gallerybox\">")?;

        let mut outline = <_>::default();
        let mut inner = Document::<ParseHalf<'_>>::new(&mut outline);
        image::render_media_with_options(&mut inner, state, &sp, &options)?;

        writeln!(out, "\t\t\t<div class=\"thumb\">{}</div>", inner.finish())?;

        write!(out, "\t\t\t")?;
        if body.options.mode.is_overlay() {
            write!(out, r#"<div class="gallerytextwrapper">"#)?;
        }
        write!(out, "<div class=\"gallerytext\">")?;
        if body.show_filename {
            let target = if let Some(title) = options.target.title()
                && let Cow::Owned(title) = image::resolve_media(&state.statics.db, title)?
            {
                Cow::Owned(LinkKind::Internal(title, InternalLinkKind::Redirect))
            } else {
                Cow::Borrowed(&options.target)
            };
            let href = image::resource_url(state, &target, None);

            let mut acc = Accumulator::new();
            acc.tag_start("a");
            acc.tag_attribute_full("href", &href);
            acc.tag_attribute_start("class");
            acc.text("galleryfilename");
            if matches!(
                body.options.caption_length,
                GalleryCaptionLength::UseCss(true)
            ) {
                acc.text(" galleryfilename-truncate");
            }
            acc.tag_attribute_end("class");
            let title = target.title().unwrap();
            acc.tag_attribute_full("title", title.key());
            acc.tag_start_end("a");
            acc.text(title.text());
            acc.tag_end("a");
            writeln!(out, "{}", acc.finish())?;
        }

        if let Some(caption) = options.caption {
            let mut outline = <_>::default();
            let mut inner = Document::<ParseHalf<'_>>::new(&mut outline);
            inner.adopt_tokens(state, &sp, caption)?;
            *out += &inner.finish();
        }

        writeln!(out, "</div>")?;
        if body.options.mode.is_overlay() {
            writeln!(out, "\t\t\t</div>")?;
        }
        writeln!(out, "\t\t</li>")?;
    }
    write!(out, "</ul>")?;

    Ok(OutputMode::Html)
}

/// Parses `<gallery>` options from `arguments` using `state`. Returns the
/// HTML start tag of the gallery, plus options required to render the body.
fn parse_gallery_tag<'a>(
    state: &mut State<'_, '_, '_>,
    arguments: &'a ExtensionTag<'_, '_, '_>,
) -> Result<(String, GalleryBody<'a>), Error> {
    let mut attrs = AttributeFilter::new(Accumulator::new());
    let mut class = <_>::default();
    let mut has_widths = <_>::default();
    let mut show_thumbnails = <_>::default();
    let mut style = <_>::default();

    let mut gallery = GalleryBody::new(state.statics.db.config().gallery_options);
    attrs.tag_start("ul");
    for attribute in arguments.iter() {
        let (name, value) = if let Some(name) = attribute.name(state, arguments.sp)? {
            (name, Some(attribute.value(state, arguments.sp)?))
        } else {
            (attribute.value(state, arguments.sp)?, None)
        };

        match name.as_ref() {
            "caption" => gallery.caption = value,
            "class" => class = value.unwrap_or_default(),
            "heights" => {
                if let Some(value) = value
                    && let (Some(value), _) = image::parse_dims(&value)
                    && value > 0
                {
                    gallery.options.height = value;
                }
            }
            "mode" => {
                if let Some(value) = value
                    && let Ok(value) = value.parse()
                {
                    gallery.options.mode = value;
                }
            }
            "perrow" => {
                if let Some(value) = value
                    && let Ok(value) = value.parse()
                {
                    gallery.options.per_row = (value > 0).then_some(value);
                }
            }
            "showfilename" => gallery.show_filename = true,
            "showthumbnails" => show_thumbnails = true,
            "style" => style = value.unwrap_or_default(),
            "widths" => {
                if let Some(value) = value
                    && let (Some(value), _) = image::parse_dims(&value)
                    && value > 0
                {
                    gallery.options.width = value;
                    has_widths = true;
                }
            }
            name => {
                let value = value.map_or(<_>::default(), |s| s.map(decode_html));
                attrs.tag_attribute_full(name, &value);
            }
        }
    }

    if show_thumbnails && gallery.options.mode.is_slideshow() {
        attrs.tag_attribute_full("data-showthumbnails", "1");
    }

    attrs.tag_attribute_start("class");
    if !class.is_empty() {
        attrs.text(&class);
        attrs.text(" ");
    }
    attrs.text("gallery ");
    attrs.text("mw-gallery-");
    attrs.text(gallery.options.mode.as_str());
    attrs.tag_attribute_end("class");

    if gallery.options.per_row.is_some() || has_widths || !style.is_empty() {
        attrs.tag_attribute_start("style");
        if gallery.options.per_row.is_some() || has_widths {
            attrs.text("grid-template-columns:repeat(");
            if let Some(per_row) = gallery.options.per_row {
                attrs.text(&per_row.to_string());
            } else {
                attrs.text("auto-fill");
            }
            attrs.text(",");
            if has_widths {
                attrs.text(&gallery.options.width.to_string());
                attrs.text("px");
            } else {
                attrs.text("1fr");
            }
            attrs.text(");");
        }
        attrs.text(&style);
        attrs.tag_attribute_end("style");
    }

    attrs.tag_start_end("ul");

    Ok((attrs.finish(), gallery))
}

/// The `<graph>` extension tag.
/// <https://www.mediawiki.org/w/index.php?oldid=7692802>
fn graph(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    // The graph extension used TRY_FIXING | STRIP_COMMENTS.
    // TRY_FIXING would run `preg_replace('/,([ \t]*[}\]][^"\r\n]*([\r\n]|$)|[ \t]*[\r\n][ \t\r\n]*[}\]])/', '$1', $value, -1, $count)`
    // if the value failed to parse as JSON to eliminate trailing commas
    let body = strip_comments(arguments.body()).map_err(|err| Error::Extension(Box::new(err)))?;

    // Possible attributes: fallback, fallbackWidth
    let result = vega2_rs::spec_to_svg(&body, state.statics.base_time)
        .map_err(|err| Error::Extension(Box::new(err)))?;
    write!(out, "{result}")?;
    Ok(OutputMode::Html)
}

/// Strips JavaScript-style comments from a JSON string using the MediaWiki
/// algorithm.
fn strip_comments(input: &str) -> Result<Cow<'_, str>, peg::error::ParseError<peg::str::LineCol>> {
    let mut out = String::new();
    let mut cursor = 0;
    // TODO: For most accurate error reporting of line numbers from the
    // downstream parser, this should also emit newlines in multiline comments.
    while cursor != input.len() {
        let (chunk, end) = strip_comments::part(&input[cursor..]).map_err(|mut err| {
            err.location = peg::Parse::position_repr(input, cursor + err.location.offset);
            err
        })?;

        if end == input.len() && out.is_empty() {
            return Ok(Cow::Borrowed(input));
        }

        // This could be more efficient by not allocating unless there are 2+
        // chunks, but I could also do something better with my time
        out += chunk;
        cursor += end;
    }

    Ok(Cow::Owned(out))
}

peg::parser! {grammar strip_comments() for str {
    #[no_eof]
    pub rule part() -> (&'input str, usize)
    = (comment() / ![_]) p:position!() { ("", p) }
    / c:$(code()) p:position!() { (c, p) }

    rule code()
    = (string() / (!comment() [_]))+

    rule string()
    = "\"" ("\\\"" / [^'"'])* "\""

    rule comment()
    = "//" [^'\n']* &("\n" / ![_])
    // MW did not care if the last multiline comment was malformed
    / "/*" (!"*/" [_])* ("*/" / ![_])
}}

/// The `<indicator>` extension tag.
/// <https://www.mediawiki.org/wiki/Help:Page_status_indicators>
fn indicator(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    // TODO: This is probably a general useful function, considering how many
    // times `is_ascii_whitespace` shows up!
    fn not_empty(value: Cow<'_, str>) -> Option<Cow<'_, str>> {
        value
            .contains(|c: char| !c.is_ascii_whitespace())
            .then_some(value)
    }

    let Some(name) = arguments.get(state, "name")?.and_then(not_empty) else {
        let error =
            state
                .statics
                .messages
                .find_or_default(["invalid-indicator-name"], None, true)?;
        write!(out, r#"<span class="error">{error}</span>"#)?;
        return Ok(OutputMode::Html);
    };

    let (sp, body) = arguments.parse_body(state)?;
    let image = body
        .iter()
        .find_map(|token| {
            #[rustfmt::skip]
            let Token::Link { target, .. } = &token.node else {
                return None;
            };

            let target = match sp.eval(state, target) {
                Ok(target) => Title::new(state.statics.db.config(), &target, None).ok()?,
                Err(err) => return Some(Err(err)),
            };

            (target.is_in_namespace(Namespace::FILE)).then_some(Ok(token))
        })
        .transpose()?;

    if let Some(image) = image {
        let mut outline = <_>::default();
        let mut out =
            Document::<ParseFully<'_>>::new((&mut outline, state.target_converter.clone()));
        out.adopt_token(state, &sp, image)?;
        let indicator = out.finish();
        state.globals.indicators.insert(name.to_string(), indicator);
    }

    Ok(OutputMode::Empty)
}

/// The `<langconvert>` extension tag.
fn lang_convert(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    fn validate_dont_parse(
        state: &mut State<'_, '_, '_>,
    ) -> impl FnOnce(Cow<'_, str>) -> Option<Locale> {
        |code| {
            let code = lang_to_bcp47::<false>(&code);
            if state
                .statics
                .db
                .config()
                .language_conversions
                .contains_key(&bcp47_to_lang(&code))
            {
                code.parse().ok()
            } else {
                None
            }
        }
    }

    let from = arguments
        .get(state, "from")?
        .and_then(validate_dont_parse(state));
    let to = arguments
        .get(state, "to")?
        .and_then(validate_dont_parse(state));

    if let (Some(from), Some(to)) = (from, to)
        && from.id.language == to.id.language
        && let Some(convert) = libwikitext_convert::converter(&from)
    {
        let body = preprocess_frame(state, arguments.sp, arguments.body(), ExpandMode::Normal)?;
        let sp = arguments.sp.clone_with_source(FileMap::new(&body));
        let root = state.statics.parser.parse(&sp.source)?;
        let mut outline = <_>::default();
        let mut document = Document::<ParseTranslate<'_>>::new((&mut outline, (convert, to)));
        document.adopt_tokens(state, &sp, &root)?;
        write!(out, "{}", document.finish())?;
    } else {
        let error =
            state
                .statics
                .messages
                .find_or_default(["invalid-langconvert-attrs"], None, true)?;
        write!(out, r#"<span class="error">{error}</span>"#)?;
    }

    Ok(OutputMode::NoWiki)
}

/// A [`DocumentSink`] for rendering a “half parsed” Wikitext document.
/// This is equivalent to `Parser::recursiveTagParse`.
pub(super) struct ParseTranslate<'a>(
    AttributeFilter<OutlineGenerator<'a, ReplaceText<Accumulator>>>,
);

impl<'a> DocumentSink for ParseTranslate<'a> {
    const LIST_ITEMS: bool = false;
    const UNSTRIP_MARKERS: bool = false;

    type Args = (&'a mut Outline, (Converter, Locale));

    #[inline]
    fn new((outline, (converter, to)): Self::Args) -> Self
    where
        Self: Sized,
    {
        Self(AttributeFilter::new(OutlineGenerator::new(
            outline,
            ReplaceText::new(converter, to, Accumulator::new()),
        )))
    }

    #[inline]
    fn lang_terms(&mut self) -> Option<&mut ReplaceTextDictionary> {
        None
    }

    #[inline]
    fn set_in_caption(&mut self, _: bool) {}

    #[inline]
    fn set_in_list(&mut self, _: bool) {}
}

impl Sink for ParseTranslate<'_> {
    #[inline]
    fn comment_end(&mut self) {
        self.0.comment_end();
    }

    #[inline]
    fn comment_start(&mut self) {
        self.0.comment_start();
    }

    #[inline]
    fn entity(&mut self, value: char, raw: &str) {
        self.0.entity(value, raw);
    }

    #[inline]
    fn finish(self) -> String {
        self.0.finish()
    }

    #[inline]
    fn new_line(&mut self) {
        self.0.new_line();
    }

    #[inline]
    fn strip_marker(&mut self, marker: &StripMarker<'_>) {
        self.0.strip_marker(marker);
    }

    #[inline]
    fn tag_attribute_end(&mut self, name: &str) {
        self.0.tag_attribute_end(name);
    }

    #[inline]
    fn tag_attribute_start(&mut self, name: &str) {
        self.0.tag_attribute_start(name);
    }

    #[inline]
    fn tag_end(&mut self, name: &str) {
        self.0.tag_end(name);
    }

    #[inline]
    fn tag_start(&mut self, name: &str) {
        self.0.tag_start(name);
    }

    #[inline]
    fn tag_start_end(&mut self, name: &str) {
        self.0.tag_start_end(name);
    }

    #[inline]
    fn text(&mut self, text: &str) {
        self.0.text(text);
    }
}

/// The `<mapframe>` extension tag.
/// <https://www.mediawiki.org/wiki/Extension:Kartographer>
fn map_frame(
    out: &mut String,
    _: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    // TODO: Params: width (number, "100%", "full"), height (number), zoom
    // (0-19, default 12), latitude, longitude, align ("left", "center",
    // "right"), mapstyle ("osm", "osm-intl"), lang (code or "local"), alt,
    // text, frameless

    // TODO: Actually parse whatever JSON is there and emit a map
    let body = strtr(
        arguments.body(),
        &[
            ("-{", "-&#123;"),
            ("}-", "&#125;-"),
            ("<", "&lt;"),
            (">", "&gt;"),
        ],
    );
    write!(out, "<pre>{body}</pre>")?;
    Ok(OutputMode::Html)
}

/// The `<math>` extension tag.
/// <https://www.mediawiki.org/wiki/Special:MyLanguage/Extension:Math>
fn math(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    let latex = arguments.body();

    // TODO: Undocumented 'id' attribute

    // TODO: This might not be accurate enough to MW.
    // In MW:
    // * 'block' wraps "{\displaystyle{latex}}"
    // * 'inline' wraps "{\textstyle{latex}}"
    // * 'linebreak' is also an option, wraps "\[{latex}\]"
    let mode = if let Some(value) = arguments.get(state, "display")?
        && value == "block"
    {
        math_core::MathDisplay::Block
    } else {
        math_core::MathDisplay::Inline
    };

    let config = math_core::MathCoreConfig {
        ignore_unknown_commands: true,
        ..Default::default()
    };

    match math_core::LatexToMathML::new(config)
        .unwrap()
        .convert_with_local_counter(latex, mode)
    {
        Ok(maths) => {
            out.write_str(&escape(&maths))?;
        }
        Err(err) => {
            write!(
                out,
                r#"<span class="error texerror">{}</span>"#,
                escape_all(&err.to_string())
            )?;
        }
    }

    Ok(OutputMode::Html)
}

/// The `<nowiki>` extension tag.
fn no_wiki(
    out: &mut String,
    _: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    write!(out, "{}", escape_no_wiki(arguments.body()))?;
    Ok(OutputMode::NoWiki)
}

/// The `<poem>` extension tag.
/// <https://www.mediawiki.org/wiki/Extension:Poem>
fn poem(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    let source = arguments.body();
    // The lines iterator strips a trailing newline
    let source = source
        .strip_prefix("\r\n")
        .or_else(|| source.strip_prefix('\n'))
        .unwrap_or(source);

    let class = arguments.get(state, "class")?.unwrap_or_default();
    let nl = arguments.get(state, "compact")?.map_or("\n", |_| "");
    let mut text = format!(r#"<div class="poem {class}">{nl}"#);
    let mut iter = source.lines().peekable();
    while let Some(line) = iter.next() {
        if let Some(indent) = line.find(|c: char| c != ':')
            && indent != 0
        {
            write!(
                text,
                r#"<span class="mw-poem-indented" style="margin-inline-start: {indent}em">{}</span>"#,
                &line[indent..]
            )?;
        } else if let Some(spaces) = line.find(|c: char| c != ' ')
            && spaces != 0
        {
            for _ in 0..spaces {
                write!(text, "&nbsp;")?;
            }
            write!(text, "{}", &line[spaces..])?;
        } else {
            write!(text, "{line}")?;
        }

        if line.ends_with("----") {
            writeln!(text)?;
        } else if iter.peek().is_some() {
            writeln!(text, "<br>")?;
        }
    }
    write!(text, "{nl}</div>")?;

    let body = eval_string(state, arguments.sp, &text, false)?.replace("<hr><br>", "<hr>");
    let body = state.strip_markers.unstrip_all(&body);
    write!(out, "{body}")?;

    Ok(OutputMode::Html)
}

/// The `<pre>` extension tag.
fn pre(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    // “Backwards-compatibility hack”
    static STRIP_NOWIKI: LazyLock<Regex> = LazyLock::new(|| {
        RegexBuilder::new("<nowiki>(.*?)</nowiki>")
            .dot_matches_new_line(true)
            .case_insensitive(true)
            .build()
            .unwrap()
    });

    // TODO: This should not be doing this quite like this. `&mut String` should
    // be allowed as a sink output or something. And this filter should be put
    // somewhere other than emitters, probably.
    let mut attrs = AttributeFilter::new(Accumulator::new());
    attrs.tag_start("pre");
    for attribute in arguments.iter() {
        let value = attribute.value(state, arguments.sp)?;
        let name = attribute
            .name(state, arguments.sp)?
            .unwrap_or(value.clone());

        if name == "format" {
            continue;
        }

        // ha ha kill me
        // TODO: This is supposed to be a thing that `#tag` does, not here.
        let value = if arguments.from_parser_fn
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            Cow::Borrowed(&value[1..value.len() - 1])
        } else {
            decode_html(value.as_ref())
        };

        attrs.tag_attribute_full(&name, &strip::kill(&value));
    }
    attrs.tag_start_end("pre");
    write!(out, "{}", attrs.finish())?;

    let process_wikitext = arguments.get(state, "format")?.as_deref() == Some("wikitext");

    let body = if process_wikitext {
        Cow::Owned(arguments.eval_body(state)?)
    } else {
        STRIP_NOWIKI
            .replace_all(arguments.body(), "$1")
            .map(|body| strtr(body, &[("<", "&lt;"), (">", "&gt;")]))
    };

    write!(out, "{body}</pre>")?;
    Ok(OutputMode::Html)
}

/// A reference.
#[derive(Debug)]
struct Ref {
    /// The page-unique anchor ordinal.
    id: NonZeroU16,
    /// The index of the name in [`RefGroup::named`].
    name: Option<u16>,
    /// The range of the reference in [`References::text`].
    range: Range<usize>,
}

/// A group of stored citation references.
#[derive(Debug, Default)]
struct RefGroup {
    /// The references in the group.
    entries: Vec<Ref>,
    /// A map from named references to their indexes in [`Self::entries`].
    named: IndexMap<String, u16>,
}

/// Stored citation references.
#[derive(Debug, Default)]
pub(crate) struct References {
    /// The reference groups. For compatibility, the default group is an empty
    /// string.
    groups: HashMap<String, RefGroup>,
    /// The counter for generating page-unique anchor IDs.
    last_id: u16,
    /// The stack of nested `<references>` group names. Used for `<ref>`s inside
    /// of `<references>`.
    stack: Vec<String>,
    /// Bump allocation of reference text.
    text: String,
}

impl References {
    /// Appends text to a named reference, separated by a single space. If the
    /// reference does not already exist, it is created.
    fn append_named(&mut self, group: String, name: &str, value: &str) {
        let group = self.groups.entry(group).or_default();
        if let Some(Ref { range, .. }) = group
            .named
            .get(name)
            .and_then(|index| group.entries.get_mut(usize::from(*index)))
        {
            if range.end == self.text.len() {
                if !Range::is_empty(range) {
                    self.text.push(' ');
                }
                self.text += value;
                range.end = self.text.len();
            } else {
                let old_range = range.clone();
                range.start = self.text.len();
                if !old_range.is_empty() {
                    self.text.extend_from_within(old_range);
                    self.text.push(' ');
                }
                self.text += value;
                range.end = self.text.len();
            }
        } else {
            let range = self.text.len()..(self.text.len() + value.len());
            let (name, _) = group
                .named
                .insert_full(name.to_owned(), group.entries.len().try_into().unwrap());
            group
                .entries
                .push(Self::make_ref(&mut self.last_id, Some(name), range));
            self.text += value;
        }
    }

    /// Adds a named reference with the given text. If the reference already
    /// exists and contains text, this call does nothing. Returns the display ID
    /// and page-unique ordinal for the reference.
    fn insert_named(
        &mut self,
        group_name: String,
        name: &str,
        value: &str,
    ) -> (String, NonZeroU16) {
        let group = self.groups.entry(group_name.clone()).or_default();
        if let Some(index) = group.named.get(name).copied().map(usize::from) {
            // TODO: 'cite_error_references_duplicate_key'
            let &Ref { ref range, id, .. } = &group.entries[index];
            let key = Self::make_id(&group_name, index);

            // Some pages like 'Wikidata' create empty named refs and then
            // populate the data later
            if range.is_empty() && !value.is_empty() {
                self.append_named(group_name, name, value);
            }

            return (key, id);
        }

        let range = self.text.len()..(self.text.len() + value.len());
        self.text += value;

        let key = Self::make_id(&group_name, group.entries.len());
        let (name, _) = group
            .named
            .insert_full(name.to_owned(), group.entries.len().try_into().unwrap());
        let r = Self::make_ref(&mut self.last_id, Some(name), range);
        let id = r.id;
        group.entries.push(r);
        (key, id)
    }

    /// Adds an named reference with the given text. Returns the display ID
    /// and page-unique ordinal for the reference.
    fn insert_unnamed(&mut self, group: String, value: &str) -> (String, NonZeroU16) {
        let range = self.text.len()..(self.text.len() + value.len());
        self.text += value;

        let name = group.clone();
        let group = self.groups.entry(group).or_default();
        let key = Self::make_id(&name, group.entries.len());
        self.last_id += 1;
        // SAFETY: The ID is always incremented first.
        let id = unsafe { NonZeroU16::new_unchecked(self.last_id) };
        group.entries.push(Ref {
            id,
            name: None,
            range,
        });
        (key, id)
    }

    /// Returns an iterator over the references in the given `group`, or `None`
    /// if no such group exists.
    fn iter_group(
        &mut self,
        group: &str,
    ) -> Option<impl Iterator<Item = (&str, Option<&str>, NonZeroU16)>> {
        let group = self.groups.get(group)?;
        let text = &self.text;
        let named = &group.named;
        Some(group.entries.iter().map(|r| {
            let text = &text[r.range.clone()];
            let name = r
                .name
                .and_then(|index| named.get_index(index.into()).map(|(k, _)| k.as_str()));
            let id = r.id;
            (text, name, id)
        }))
    }

    /// Encodes forward and backward reference anchors for an ID.
    fn make_anchors(name: Option<&str>, id: NonZeroU16) -> (String, String) {
        let name = name.unwrap_or_default();
        let id = if name.is_empty() {
            format_args!("{id}")
        } else {
            format_args!("{name}-{id}")
        };
        (
            escape_id(&format!("cite_ref-{id}"), AnchorEncodeMode::Html5)
                .map(html_escape::encode_double_quoted_attribute)
                .into_owned(),
            escape_id_url(&format!("cite_note-{id}"), AnchorEncodeMode::Html5)
                .map(html_escape::encode_double_quoted_attribute)
                .into_owned(),
        )
    }

    /// Makes a unique key for a grouped reference.
    fn make_id(group: &str, index: usize) -> String {
        let index = index + 1;
        if group.is_empty() {
            index.to_string()
        } else {
            match group {
                "decimal" => index.to_string(),
                "lower-alpha" => Self::make_id_alpha(index - 1, 'a', 26),
                "upper-alpha" => Self::make_id_alpha(index - 1, 'A', 26),
                "lower-greek" => Self::make_id_alpha(index - 1, 'α', 24),
                "upper-greek" => Self::make_id_alpha(index - 1, 'Α', 24),
                "lower-roman" => format!("{:x}", Roman::from(i16::try_from(index).unwrap())),
                "upper-roman" => format!("{:X}", Roman::from(i16::try_from(index).unwrap())),
                _ => format!("{group} {index}"),
            }
        }
    }

    /// Makes an alphabetic ordinal key.
    fn make_id_alpha(mut n: usize, base: char, alphabet_size: usize) -> String {
        let mut buf = ['\0'; 8];
        let mut index = 0;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "`alphabet_size` is always ≤u32::MAX"
        )]
        loop {
            buf[index] = char::from_u32(u32::from(base) + (n % alphabet_size) as u32).unwrap();
            n /= alphabet_size;
            index += 1;
            if n == 0 {
                break;
            }
        }
        buf[..index].iter().rev().collect()
    }

    /// Creates a `Ref` for a reference with the given ordinal counter `id`,
    /// optional `name` index, and text `range`.
    fn make_ref(id: &mut u16, name: Option<usize>, range: Range<usize>) -> Ref {
        *id += 1;
        Ref {
            // SAFETY: The ID is always incremented first.
            id: unsafe { NonZeroU16::new_unchecked(*id) },
            name: name.map(|name| name.try_into().unwrap()),
            range,
        }
    }

    /// Removes the given `group` from the references.
    // TODO: It would be nice to combine this with `iter_group` and have one
    // method `take_group` that removes the group as it makes the iterator, but
    // having the reference names stored in `IndexMap` keys makes it practically
    // impossible to do this without undesirable string cloning.
    fn remove(&mut self, group: &str) {
        self.groups.remove(group);
    }
}

/// The `<ref>` extension tag.
/// <https://www.mediawiki.org/wiki/Special:MyLanguage/Extension:Cite>
fn r#ref(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    // (1) Due to transclusion it is necessary to render immediately instead of
    //     storing the node list for later, since rendering later would require
    //     retaining the stack frame too.
    // (2) In MW, this does a half-parse, not a full-parse. It works there
    //     because general strip markers are unstripped before block-level pass.
    //     Since wiki.rs controls the strip marker contents, and there is no API
    //     for Lua scripts to peek generic strip markers, there should be no
    //     substantive difference for running a full-parse (though I bet there
    //     will be some language conversion related edge-case that makes a fool
    //     of me for saying this).
    let reference = eval_string(state, arguments.sp, arguments.body().trim_ascii(), true)?;

    let group = arguments.get(state, "group")?.as_deref().map_or_else(
        || {
            state
                .globals
                .references
                .stack
                .last()
                .cloned()
                .unwrap_or_default()
        },
        str::to_owned,
    );

    if let Some(follow) = arguments.get(state, "follow")? {
        state
            .globals
            .references
            .append_named(group, &follow, &reference);
        return Ok(OutputMode::Empty);
    }

    let name = arguments.get(state, "name")?;

    let id = if let Some(name) = &name {
        Some(
            state
                .globals
                .references
                .insert_named(group, name, &reference),
        )
    } else if !reference.is_empty() {
        Some(state.globals.references.insert_unnamed(group, &reference))
    } else {
        None
    };

    Ok(if let Some((display, id)) = id {
        let (from, to) = References::make_anchors(name.as_deref(), id);
        write!(
            out,
            r##"<span class="reference" id="{from}"><a href="#{to}">{display}</a></span>"##
        )?;
        OutputMode::Html
    } else {
        OutputMode::Empty
    })
}

/// The `<references>` extension tag.
/// <https://www.mediawiki.org/wiki/Special:MyLanguage/Extension:Cite>
fn references(
    out: &mut String,
    mut state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    let group = arguments
        .get(state, "group")?
        .as_deref()
        .map_or(<_>::default(), str::to_owned);

    // Here, someone vibed the idea that the references tag -- which is supposed
    // to be an output -- should also accept content, which we must now evaluate
    // purely for the side effect that someone shoved a `<ref>` in there. This
    // is codified behaviour by 'Template:Reflist' having a `refs` property, and
    // is used on the page 'Donkey' (probably among thousands of others).
    // The Cite extension actually maintains a stack, which feels concerning to
    // me, since it means someone thought about what happens when you have refs
    // inside refs, and that sounds like a cursed thing to have to think about.
    if arguments.body.is_some() {
        state.globals.references.stack.push(group.clone());
        let mut state = scopeguard::guard(&mut state, |state| {
            state.globals.references.stack.pop();
        });
        arguments.eval_body(&mut state)?;
    }

    // TODO: For multiple references to the same name, there should be backrefs
    // to all of them, not just the first one.
    let mode = if let Some(refs) = state.globals.references.iter_group(&group) {
        write!(out, r#"<ol class="references">"#)?;
        for (index, (text, name, id)) in refs.enumerate() {
            if !text.is_empty() {
                let index = index + 1;
                let (from, to) = References::make_anchors(name, id);
                write!(
                    out,
                    r##"<li value="{index}" id="{to}" class="mw-cite-backlink"><a href="#{from}">^</a> {text}</li>"##
                )?;
            }
        }
        write!(out, "</ol>")?;
        OutputMode::Html
    } else {
        OutputMode::Empty
    };

    state.globals.references.remove(&group);
    Ok(mode)
}

/// Stored ranges for labelled section transclusion.
///
/// These are not currently used for anything; Lua modules which perform
/// transclusion sniff these tags themselves.
#[derive(Debug, Default)]
pub(crate) struct LabelledSections {
    /// A map from an article title to a map of the ranges of labelled sections
    /// within the article.
    titles: HashMap<String, HashMap<String, Range<usize>>>,
}

/// The `<section>` extension tag.
/// <https://en.wikipedia.org/wiki/Help:Labeled_section_transclusion>
fn section(
    _: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    // `{{#tag: ... }}` may have no bounds if it was invoked from a script for
    // some reason
    let Some(bounds) = arguments.span else {
        return Ok(OutputMode::Empty);
    };

    let begin = arguments.get(state, "begin")?;
    let end = arguments.get(state, "end")?;

    let title = state
        .globals
        .sections
        .titles
        .entry(arguments.sp.name.key().to_owned())
        .or_default();

    if let Some(name) = begin {
        title.insert(name.to_string(), bounds.into_range());
    }

    if let Some(name) = end
        && let Some(section) = title.get_mut(name.as_ref())
    {
        section.end = bounds.start as usize;
    }

    Ok(OutputMode::Empty)
}

/// The `<syntaxhighlight>` extension tag.
/// <https://www.mediawiki.org/wiki/Special:MyLanguage/Extension:Syntaxhighlight>
fn syntax_highlight(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    static SS: LazyLock<syntect::parsing::SyntaxSet> = LazyLock::new(|| {
        let mut ss = syntect::parsing::SyntaxSet::load_defaults_newlines().into_builder();
        ss.add(
            syntect::parsing::SyntaxDefinition::load_from_str(
                include_str!("../../res/MediawikiNG.sublime-syntax"),
                true,
                Some("wikitext"),
            )
            .unwrap(),
        );
        ss.build()
    });

    static THEME: LazyLock<syntect::highlighting::Theme> = LazyLock::new(|| {
        let themes = syntect::highlighting::ThemeSet::load_defaults();
        themes.themes["InspiredGitHub"].clone()
    });

    // TODO: `line`, `start`, `linelinks`, `highlight`, `class`, `style`, and
    // `copy` attributes, plus undocumented `id` and `dir` attributes

    let lang = arguments
        .get(state, "lang")?
        .unwrap_or(Cow::Borrowed("txt"));

    let syntax = SS
        .find_syntax_by_token(&lang)
        .unwrap_or(SS.find_syntax_plain_text());

    let is_inline = arguments.get(state, "inline")?.is_some();

    let (tag, attrs) = if is_inline {
        ("code", "")
    } else {
        // Because this might get dumped into a `<pre>`, make it a `<div>` like
        // how the MW extension does it.
        ("div", r#" role="code""#)
    };

    write!(out, r#"<{tag}{attrs} class="mw-highlight">"#)?;

    let body = state.strip_markers.unstrip_no_wiki(arguments.body());
    let body = if is_inline {
        body.trim_ascii()
    } else {
        body.trim_start_matches('\n').trim_ascii_end()
    };

    // TODO: To prevent graf wrapping, MW wraps the contents in a nowiki strip
    // marker. This actually does not work right now because the recursive
    // unstripping of markers in `Document` means that nested nowiki get
    // unstripped at the same time as general markers get unstripped. This
    // probably wrecks some other edge cases and needs to be fixed eventually,
    // but in the meantime, a less accurate but probably less stupid alternative
    // is used where newlines are replaced by `<br>`.

    let mut highlighter = syntect::easy::HighlightLines::new(syntax, &THEME);
    for line in syntect::util::LinesWithEndings::from(body) {
        let regions = highlighter
            .highlight_line(line.trim_ascii_end(), &SS)
            .map_err(|err| Error::Extension(Box::new(err)))?;
        syntect::html::append_highlighted_html_for_styled_line(
            &regions[..],
            syntect::html::IncludeBackground::No,
            out,
        )
        .map_err(|err| Error::Extension(Box::new(err)))?;

        if line.ends_with('\n') {
            if is_inline {
                out.push(' ');
            } else {
                *out += "<br>";
            }
        }
    }

    if out.ends_with("<br>") {
        out.truncate(out.len() - "<br>".len());
    }

    write!(out, "</{tag}>")?;
    Ok(OutputMode::Html)
}

/// The `<templatedata>` extension tag.
/// <https://www.mediawiki.org/wiki/Special:MyLanguage/Extension:TemplateData>
fn template_data(
    out: &mut String,
    _: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    // TODO: Actually parse the JSON and emit a table
    let body = strtr(
        arguments.body(),
        &[
            ("-{", "-&#123;"),
            ("}-", "&#125;-"),
            ("<", "&lt;"),
            (">", "&gt;"),
        ],
    );
    write!(out, "<pre>{body}</pre>")?;
    Ok(OutputMode::Html)
}

/// The `<timeline>` extension tag.
/// <https://www.mediawiki.org/wiki/Special:MyLanguage/Extension:EasyTimeline>
fn timeline(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    if let Some(body) = arguments.body {
        let options = LinkKindOptions {
            base_uri: &state.statics.base_uri,
            interwiki_map: &state.statics.db.config().interwiki_map,
            paths: &state.statics.paths,
        };

        let result = easytimeline::timeline_to_svg(body, |request| {
            use easytimeline::{TextSpan, TranslateResponse};
            let (text, link) = match request.span {
                TextSpan::ExternalLink { target, text } => (
                    text,
                    Some(LinkKind::External((*target).into(), ExternalLinkKind::Text)),
                ),
                TextSpan::Link { target, text } => (
                    text,
                    Title::new(state.statics.db.config(), target, None)
                        .ok()
                        .map(LinkKind::from_title),
                ),
                TextSpan::Text(text) => (
                    text,
                    request
                        .url
                        .map(|target| LinkKind::External(target.into(), ExternalLinkKind::Text)),
                ),
            };
            TranslateResponse {
                text: Cow::Borrowed(text),
                url: link.map(|link| Cow::Owned(link.to_string(&options, None))),
            }
        })
        .map_err(|err| Error::Extension(Box::new(err)))?;
        write!(out, r#"<figure class="wiki-rs-timeline">{result}</figure>"#)?;
    }
    Ok(OutputMode::Html)
}

/// Collected template style data.
#[derive(Debug, Default)]
pub(crate) struct Styles {
    /// The names of the included CSS files.
    sources: HashSet<String>,
    /// The accumulated CSS data.
    pub text: String,
}

impl Styles {
    /// Inserts CSS from the article given in `src` using an optional wrapper.
    pub fn insert<Db>(&mut self, db: &Db, src: &str, wrapper: Option<&str>) -> Result<()>
    where
        Db: DatabaseProvider + ?Sized,
        Error: From<Db::Error>,
    {
        let key = if let Some(wrapper) = wrapper {
            format!("{src}{wrapper}")
        } else {
            src.to_owned()
        };

        if self.sources.contains(&key) {
            return Ok(());
        }

        if let Ok(title) = Title::new(db.config(), src, Some(Namespace::TEMPLATE))
            && let Some(css) = db.get(&title)?
        {
            if let Some(wrapper) = wrapper {
                writeln!(self.text, "{wrapper} {{ {} }}", css.body())?;
            } else {
                self.text += css.body();
                self.text.push('\n');
            }
        } else {
            log::warn!("Could not load CSS from '{src}'");
        }

        self.sources.insert(key);
        Ok(())
    }
}

/// The `<templatestyles>` extension tag.
/// <https://www.mediawiki.org/wiki/Special:MyLanguage/Extension:TemplateStyles>
fn template_styles(
    _: &mut String,
    state: &mut State<'_, '_, '_>,
    arguments: &ExtensionTag<'_, '_, '_>,
) -> Result {
    let src = arguments.get(state, "src")?;
    if let Some(src) = src {
        let wrapper = arguments.get(state, "wrapper")?;
        state
            .globals
            .styles
            .insert(&state.statics.db, &src, wrapper.as_deref())?;
    }
    Ok(OutputMode::Empty)
}

/// The signature of an extension tag function.
type ExtensionTagFn = fn(&mut String, &mut State<'_, '_, '_>, &ExtensionTag<'_, '_, '_>) -> Result;

/// All supported extension tags.
static EXTENSION_TAGS: phf::Map<&'static str, ExtensionTagFn> = phf::phf_map! {
    "chem" => math,
    "gallery" => gallery,
    "graph" => graph,
    "indicator" => indicator,
    "langconvert" => lang_convert,
    "mapframe" => map_frame,
    "math" => math,
    "nowiki" => no_wiki,
    "poem" => poem,
    "pre" => pre,
    "ref" => r#ref,
    "references" => references,
    "section" => section,
    "source" => syntax_highlight,
    "syntaxhighlight" => syntax_highlight,
    "templatedata" => template_data,
    "templatestyles" => template_styles,
    "timeline" => timeline,
};

/// The output mode of an extension tag.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputMode {
    /// The extension tag outputs nothing directly.
    Empty,
    /// The extension tag outputs HTML.
    Html,
    /// The extension tag outputs plain text.
    NoWiki,
    /// The extension tag outputs its unprocessed self.
    Raw,
}

/// Incoming extension tag arguments.
pub(crate) enum InArgs<'a, 'b> {
    /// The extension tag is invoked from a `#tag`
    /// [parser function](super::parser_fns).
    ParserFn(&'a [Kv<'b>]),
    /// The extension tag is invoked from Wikitext.
    Wikitext(&'a [Spanned<Argument>]),
}

/// Renders an extension tag.
pub(super) fn render_extension_tag(
    state: &mut State<'_, '_, '_>,
    sp: &StackFrame<'_>,
    span: Option<Span>,
    callee: &str,
    arguments: &InArgs<'_, '_>,
    body: Option<&str>,
) -> Result<Option<Either<StripMarker<'static>, String>>> {
    let (arguments, from_parser_fn) = match arguments {
        InArgs::ParserFn(kvs) => (Cow::Borrowed(*kvs), true),
        InArgs::Wikitext(attrs) => {
            // TODO: Collecting into a `Vec<Kv>` first wastes time.
            let attrs = attrs.iter().map(Kv::Argument).collect::<Vec<_>>();
            (Cow::Owned(attrs), false)
        }
    };
    let arguments = KeyCacheKvs::new(&arguments);
    let args = ExtensionTag {
        arguments: IndexedArgs {
            arguments,
            callee,
            sp,
            span,
        },
        body,
        from_parser_fn,
    };
    let mut out = String::new();
    let mode = if let Some(extension_tag) = state.statics.extension_tags.get(callee) {
        extension_tag
            .call(&mut out, &mut PluginState(state), PluginTagArgs(&args))
            .map_err(Error::Plugin)?
    } else if let Some(extension_tag) = EXTENSION_TAGS.get(callee) {
        let result = extension_tag(&mut out, state, &args);
        if let Some(span) = span {
            result.map_err(|err| Error::Node {
                frame: format!("{}$<{callee}>", sp.name),
                start: sp.source.find_line_col(span.start),
                err: Box::new(err),
            })?
        } else {
            result?
        }
    } else if span.is_some() && state.statics.db.config().extension_tags.contains(callee) {
        log::warn!("TODO: {callee} tag");
        write!(
            out,
            "&lt;{callee}&gt;{}&lt;/{callee}&gt;",
            html_escape::encode_text(&decode_html(body.unwrap_or("")))
        )?;
        OutputMode::Html
    } else {
        // Any arbitrary tag name can be passed to the `#tag` parser function
        // and then expect that a tag will be emitted as if the equivalent
        // HTML was written in its place.
        render_raw(&mut out, state, sp, callee, body, &args.arguments.arguments)?
    };

    // At least 'Module:Navbox/configuration' invokes the `#tag` parser function
    // and then stores the returned value, expecting that it can be reused. It
    // cannot, because the module is cached across page loads, so a cached strip
    // marker would be bogus if reused on subsequent pages.
    //
    // A naïve approach would be to just emit a raw extension tag and process it
    // only once it comes out the other side of the module, but this does not
    // work for a few reasons reasons: one, Wikitext can’t contain extension
    // tags like `<pre>`, and modules expect to emit HTML `<pre>`; two, running
    // the extension tag out of order for non-cached calls will cause things to
    // end up missing or in the wrong order (e.g. `{{#tag:ref}}` in a module,
    // followed by `<references>` in a template, would cause the ref to
    // disappear or end up in a different, wrong `<references>`).
    //
    // The ‘solution’ in this case is to run the extension tag normally, but
    // instead of emitting a strip marker, emit a hybrid that contains both the
    // strip marker ID (used for the current page) and the original tag data
    // (for all future pages). In the latter case there is still a chance that
    // the call shows up too late since once the module reuses the cached string
    // there is no catching it until after the module returns, but surely nobody
    // would ever write a module *that* dumb, right? Right?
    Ok(if span.is_none() && !matches!(mode, OutputMode::Raw) {
        let marker = state.strip_markers.push_indexed(match mode {
            OutputMode::Empty | OutputMode::Html => StripMarker::General(out.into()),
            OutputMode::NoWiki => StripMarker::NoWiki(out.into()),
            OutputMode::Raw => panic!(),
        });
        let id = state.statics.vm_cache_marker_id;
        state.statics.vm_cache_marker_id += 1;
        let mut tag = format!(r#"<wiki-rs-cached id="{id}" marker="-{callee}-{marker:x}">"#);
        render_raw(&mut tag, state, sp, callee, body, &args.arguments.arguments)?;
        tag.push_str("</wiki-rs-cached>");
        state.vm_request_cache.insert(id);
        Some(Either::Right(tag))
    } else {
        match mode {
            OutputMode::Empty => None,
            OutputMode::Html => Some(Either::Left(StripMarker::General(out.into()))),
            OutputMode::NoWiki => Some(Either::Left(StripMarker::NoWiki(out.into()))),
            OutputMode::Raw => Some(Either::Right(out)),
        }
    })
}

/// Evaluates a Wikitext string as a document fragment, returning the rendered
/// fragment.
pub(super) fn eval_string(
    state: &mut State<'_, '_, '_>,
    sp: &StackFrame<'_>,
    text: &str,
    fully_parse: bool,
) -> Result<String> {
    // TODO: Is this really the correct mode? Should there be a third mode for
    // extensions and modules, which does not erase `\x7f` from the source,
    // since that is only supposed to be illegal coming from article sources?
    let source = preprocess_frame(state, sp, text, ExpandMode::Normal)?;
    eval_plugin(state, sp, &source, fully_parse)
}

/// Re-emits an extension tag.
fn render_raw(
    out: &mut String,
    state: &mut State<'_, '_, '_>,
    sp: &StackFrame<'_>,
    callee: &str,
    body: Option<&str>,
    arguments: &KeyCacheKvs<'_, '_>,
) -> Result {
    write!(out, "<{callee}")?;
    for attr in arguments.iter() {
        let value = attr.value(state, sp)?.map(html_escape::encode_safe);
        if let Some(name) = attr
            .name(state, sp)?
            .map(|s| s.map(html_escape::encode_safe))
        {
            write!(out, " {name}")?;
            if !value.is_empty() {
                write!(out, r#"="{value}""#)?;
            }
        } else if !value.is_empty() {
            write!(out, " {value}")?;
        }
    }
    if let Some(body) = body
        && !body.is_empty()
    {
        write!(out, ">{body}</{callee}>")?;
    } else {
        write!(out, "/>")?;
    }
    Ok(OutputMode::Raw)
}
