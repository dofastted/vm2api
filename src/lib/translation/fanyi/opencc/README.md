# OpenCC dictionaries

The dictionaries `mcp/chinese.mjs` converts with, copied unchanged from
[OpenCC](https://github.com/BYVoid/OpenCC) `data/dictionary/` at commit
`3c518094b40d5fe2a2761b5845b911b7943d4252`. OpenCC is licensed under the Apache License 2.0;
see [LICENSE](LICENSE).

| File | Used for |
| :- | :- |
| `STPhrases.txt`, `STCharacters.txt` | Simplified → Traditional, phrases first |
| `TWPhrases.txt`, `TWVariantsPhrases.txt`, `TWVariants.txt` | Traditional → Taiwan wording and character variants |
| `TWPhrasesRev.txt`, `TWVariantsRevPhrases.txt`, `TWVariants.txt` (reversed) | Taiwan wording and variants → Traditional |
| `TSPhrases.txt`, `TSCharacters.txt` | Traditional → Simplified, phrases first |
| `CJK_Compatibility_Ideographs.txt` | Compatibility ideographs → unified ones, before either direction |

Together they follow OpenCC's `s2twp` and `tw2sp` configurations, without the regional phrase
tables OpenCC generates at build time. The software terms in `../terms/ITPhrases.txt` aren't
OpenCC's; they're the plugin's own and take precedence over these.
