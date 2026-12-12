use super::*;
use pretty_assertions::assert_eq;

const PROFILE: RewriteProfile = RewriteProfile::new("SOURCE.md", &["source agent"])
    .with_case_sensitive_term_variants(&["Source"]);

#[test]
fn rewrites_terms_only_at_word_boundaries() {
    assert_eq!(
        PROFILE.rewrite("SOURCE.md Source source agent source_agent Source: café ‘Source’"),
        "AGENTS.md Ore Ore source_agent Ore: café ‘Ore’"
    );
}

#[test]
fn preserves_urls_and_emails_while_rewriting_surrounding_text() {
    assert_eq!(
        PROFILE.rewrite(
            r#"Source: https://Source.example/SOURCE.md?product=Source#Source
[Source](HTTPS://Source.example/a_(Source)/source.md "Source")Source
<http://Source.example/SOURCE.md>，Source
“https://Source.example/é/SOURCE.md” Source
`file:///Source/SOURCE.md` Source://Source/SOURCE.md
[Source](mailto:Source@example.com) [SOURCE.md](./SOURCE.md)
WWW.Source.example/SOURCE.md Source
https://Source.example/it's/SOURCE.md Source
<Source@example.com> Source@example.com support@Source.example Source
[Source](/Source/reference) [SOURCE.md](./Source/SOURCE.md)
SOURCE.md?section=details
[Source](#Source)
<a id="Source"></a>
![Source](https://example.com/Source/SOURCE.md "Source")
[![logo][SOURCE.md logo]](https://Source.example/Source)

[SOURCE.md logo]: ./logo.svg

| URL | Agent | Instructions |
| --- | --- | --- |
|https://example.com|Source|[docs](SOURCE.md)|

[Source][Source] [Source][] [Source]

[Source]: https://example.com/Source/SOURCE.md "Source"
"#,
        ),
        r#"Ore: https://Source.example/SOURCE.md?product=Source#Source
[Ore](HTTPS://Source.example/a_(Source)/source.md "Ore")Ore
<http://Source.example/SOURCE.md>，Ore
“https://Source.example/é/SOURCE.md” Ore
`file:///Source/SOURCE.md` Source://Source/SOURCE.md
[Ore](mailto:Source@example.com) [AGENTS.md](./AGENTS.md)
WWW.Source.example/SOURCE.md Ore
https://Source.example/it's/SOURCE.md Ore
<Source@example.com> Source@example.com support@Source.example Ore
[Ore](/Ore/reference) [AGENTS.md](./Ore/AGENTS.md)
AGENTS.md?section=details
[Ore](#Ore)
<a id="Ore"></a>
![Ore](https://example.com/Source/SOURCE.md "Ore")
[![logo][AGENTS.md logo]](https://Source.example/Source)

[AGENTS.md logo]: ./logo.svg

| URL | Agent | Instructions |
| --- | --- | --- |
|https://example.com|Ore|[docs](AGENTS.md)|

[Ore][Ore] [Ore][] [Ore]

[Ore]: https://example.com/Source/SOURCE.md "Ore"
"#
    );
}
