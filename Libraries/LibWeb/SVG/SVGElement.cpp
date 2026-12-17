/*
 * Copyright (c) 2020, Matthew Olsson <mattco@serenityos.org>
 * Copyright (c) 2023, Preston Taylor <95388976+PrestonLTaylor@users.noreply.github.com>
 * Copyright (c) 2025, Jelle Raaijmakers <jelle@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/HashMap.h>
#include <AK/NeverDestroyed.h>
#include <LibGC/WeakHashSet.h>
#include <LibWeb/CSS/PropertyID.h>
#include <LibWeb/CSS/StyleComputer.h>
#include <LibWeb/CSS/StyleEngineInput.h>
#include <LibWeb/CSS/StyleValues/KeywordStyleValue.h>
#include <LibWeb/CSS/StyleValues/LengthStyleValue.h>
#include <LibWeb/CSS/StyleValues/NumberStyleValue.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/DOM/ElementRareData.h>
#include <LibWeb/DOM/ShadowRoot.h>
#include <LibWeb/HTML/AttributeNames.h>
#include <LibWeb/Layout/LayoutRustBridge.h>
#include <LibWeb/Layout/Node.h>
#include <LibWeb/Painting/BoxViews.h>
#include <LibWeb/SVG/ParserRustFFI.h>
#include <LibWeb/SVG/SVGClipPathElement.h>
#include <LibWeb/SVG/SVGDescElement.h>
#include <LibWeb/SVG/SVGElement.h>
#include <LibWeb/SVG/SVGFilterElement.h>
#include <LibWeb/SVG/SVGForeignObjectElement.h>
#include <LibWeb/SVG/SVGGradientElement.h>
#include <LibWeb/SVG/SVGGraphicsElement.h>
#include <LibWeb/SVG/SVGMaskElement.h>
#include <LibWeb/SVG/SVGPatternElement.h>
#include <LibWeb/SVG/SVGSVGElement.h>
#include <LibWeb/SVG/SVGSymbolElement.h>
#include <LibWeb/SVG/SVGTitleElement.h>
#include <LibWeb/SVG/SVGUseElement.h>
#include <LibWeb/SVG/TagNames.h>

namespace Web::SVG {

struct SVGElement::RareData final : DOM::Element::RareData {
    AK_ALLOC_WITH_KMALLOC;

    virtual void visit_edges(Cell::Visitor& visitor) override
    {
        DOM::Element::RareData::visit_edges(visitor);
        visitor.visit(corresponding_element);
    }

    Array<Utf16FlyString, 3> referenced_marker_ids;
    GC::Ptr<SVGElement> corresponding_element;

    // https://svgwg.org/svg2-draft/struct.html#TermElementInstance
    GC::WeakHashSet<SVGElement> element_instances;
};

OwnPtr<DOM::Node::RareData> SVGElement::create_rare_data() const
{
    return make<RareData>();
}

// https://svgwg.org/svg2-draft/struct.html#TermCorrespondingElement
GC::Ptr<SVGElement const> SVGElement::corresponding_element() const
{
    auto const* data = static_cast<RareData const*>(rare_data());
    if (!data)
        return nullptr;
    return data->corresponding_element;
}

void SVGElement::set_corresponding_element(Badge<SVGUseElement>, SVGElement& corresponding_element)
{
    static_cast<RareData&>(ensure_rare_data()).corresponding_element = corresponding_element;
    static_cast<RareData&>(corresponding_element.ensure_rare_data()).element_instances.set(*this);
}

SVGElement::SVGElement(DOM::RustMadePrefix prefix)
    : Element(prefix)
{
}

struct NamedPropertyID {
    NamedPropertyID(CSS::PropertyID property_id, Utf16FlyString name, std::initializer_list<Utf16FlyString> supported_elements = {})
        : id(property_id)
        , name(move(name))
        , supported_elements(supported_elements)
    {
    }
    NamedPropertyID(CSS::PropertyID property_id, std::initializer_list<Utf16FlyString> supported_elements = {})
        : NamedPropertyID(property_id, CSS::string_from_property_id(property_id).to_utf16_string(), supported_elements)
    {
    }

    CSS::PropertyID id;
    Utf16FlyString name;
    Vector<Utf16FlyString> supported_elements;
};

static ReadonlySpan<NamedPropertyID> attribute_style_properties()
{
    // https://svgwg.org/svg2-draft/styling.html#PresentationAttributes
    static auto const& properties = *new Array {
        // FIXME: The `fill` attribute and CSS `fill` property are not the same! But our support is limited enough that they are equivalent for now.
        NamedPropertyID(CSS::PropertyID::Fill),
        NamedPropertyID(CSS::PropertyID::AlignmentBaseline),
        NamedPropertyID(CSS::PropertyID::BaselineShift),
        // FIXME: The `stroke` attribute and CSS `stroke` property are not the same! But our support is limited enough that they are equivalent for now.
        NamedPropertyID(CSS::PropertyID::ClipPath),
        NamedPropertyID(CSS::PropertyID::ClipRule),
        NamedPropertyID(CSS::PropertyID::Color),
        NamedPropertyID(CSS::PropertyID::ColorInterpolation),
        NamedPropertyID(CSS::PropertyID::ColorInterpolationFilters),
        NamedPropertyID(CSS::PropertyID::Cursor),
        NamedPropertyID(CSS::PropertyID::Cx, { SVG::TagNames::circle, SVG::TagNames::ellipse }),
        NamedPropertyID(CSS::PropertyID::Cy, { SVG::TagNames::circle, SVG::TagNames::ellipse }),
        NamedPropertyID(CSS::PropertyID::D, { SVG::TagNames::path }),
        NamedPropertyID(CSS::PropertyID::Direction),
        NamedPropertyID(CSS::PropertyID::Display),
        NamedPropertyID(CSS::PropertyID::DominantBaseline),
        NamedPropertyID(CSS::PropertyID::FillOpacity),
        NamedPropertyID(CSS::PropertyID::FillRule),
        NamedPropertyID(CSS::PropertyID::Filter),
        NamedPropertyID(CSS::PropertyID::FloodColor),
        NamedPropertyID(CSS::PropertyID::FloodOpacity),
        NamedPropertyID(CSS::PropertyID::FontFamily),
        NamedPropertyID(CSS::PropertyID::FontSize),
        NamedPropertyID(CSS::PropertyID::FontSizeAdjust),
        NamedPropertyID(CSS::PropertyID::FontStyle),
        NamedPropertyID(CSS::PropertyID::FontVariant),
        NamedPropertyID(CSS::PropertyID::FontWeight),
        NamedPropertyID(CSS::PropertyID::FontWidth, "font-stretch"_utf16_fly_string),
        NamedPropertyID(CSS::PropertyID::Height, { SVG::TagNames::foreignObject, SVG::TagNames::image, SVG::TagNames::rect, SVG::TagNames::svg, SVG::TagNames::symbol, SVG::TagNames::use }),
        NamedPropertyID(CSS::PropertyID::ImageRendering),
        NamedPropertyID(CSS::PropertyID::LetterSpacing),
        NamedPropertyID(CSS::PropertyID::MarkerEnd),
        NamedPropertyID(CSS::PropertyID::MarkerMid),
        NamedPropertyID(CSS::PropertyID::MarkerStart),
        NamedPropertyID(CSS::PropertyID::Mask),
        NamedPropertyID(CSS::PropertyID::MaskType),
        NamedPropertyID(CSS::PropertyID::Opacity),
        NamedPropertyID(CSS::PropertyID::Overflow),
        NamedPropertyID(CSS::PropertyID::PaintOrder),
        NamedPropertyID(CSS::PropertyID::PointerEvents),
        NamedPropertyID(CSS::PropertyID::R, { SVG::TagNames::circle }),
        NamedPropertyID(CSS::PropertyID::Rx, { SVG::TagNames::ellipse, SVG::TagNames::rect }),
        NamedPropertyID(CSS::PropertyID::Ry, { SVG::TagNames::ellipse, SVG::TagNames::rect }),
        NamedPropertyID(CSS::PropertyID::ShapeRendering),
        NamedPropertyID(CSS::PropertyID::StopColor),
        NamedPropertyID(CSS::PropertyID::StopOpacity),
        NamedPropertyID(CSS::PropertyID::Stroke),
        NamedPropertyID(CSS::PropertyID::StrokeDasharray),
        NamedPropertyID(CSS::PropertyID::StrokeDashoffset),
        NamedPropertyID(CSS::PropertyID::StrokeLinecap),
        NamedPropertyID(CSS::PropertyID::StrokeLinejoin),
        NamedPropertyID(CSS::PropertyID::StrokeMiterlimit),
        NamedPropertyID(CSS::PropertyID::StrokeOpacity),
        NamedPropertyID(CSS::PropertyID::StrokeWidth),
        NamedPropertyID(CSS::PropertyID::VectorEffect),
        NamedPropertyID(CSS::PropertyID::TextAnchor),
        NamedPropertyID(CSS::PropertyID::TextDecoration),
        NamedPropertyID(CSS::PropertyID::TextRendering),
        NamedPropertyID(CSS::PropertyID::TextOverflow),
        NamedPropertyID(CSS::PropertyID::Transform),
        NamedPropertyID(CSS::PropertyID::Transform, "gradientTransform"_utf16_fly_string, { SVG::TagNames::linearGradient, SVG::TagNames::radialGradient }),
        NamedPropertyID(CSS::PropertyID::Transform, "patternTransform"_utf16_fly_string, { SVG::TagNames::pattern }),
        NamedPropertyID(CSS::PropertyID::TransformOrigin),
        NamedPropertyID(CSS::PropertyID::UnicodeBidi),
        NamedPropertyID(CSS::PropertyID::Visibility),
        NamedPropertyID(CSS::PropertyID::WhiteSpace),
        NamedPropertyID(CSS::PropertyID::Width, { SVG::TagNames::foreignObject, SVG::TagNames::image, SVG::TagNames::rect, SVG::TagNames::svg, SVG::TagNames::symbol, SVG::TagNames::use }),
        NamedPropertyID(CSS::PropertyID::WordSpacing),
        NamedPropertyID(CSS::PropertyID::WritingMode),
        NamedPropertyID(CSS::PropertyID::X, { SVG::TagNames::foreignObject, SVG::TagNames::image, SVG::TagNames::rect, SVG::TagNames::svg, SVG::TagNames::symbol, SVG::TagNames::use }),
        NamedPropertyID(CSS::PropertyID::Y, { SVG::TagNames::foreignObject, SVG::TagNames::image, SVG::TagNames::rect, SVG::TagNames::svg, SVG::TagNames::symbol, SVG::TagNames::use }),
    };
    return properties;
}

static HashMap<Utf16FlyString, NamedPropertyID const*> const& attribute_style_properties_by_name()
{
    static auto const& properties_by_name = *[] {
        auto* map = new HashMap<Utf16FlyString, NamedPropertyID const*>;
        for (auto const& property : attribute_style_properties())
            map->set(property.name, &property);
        return map;
    }();
    return properties_by_name;
}

static Optional<CSS::PropertyID> property_id_for_presentational_attribute(Utf16FlyString const& name, Utf16FlyString const& tag_name)
{
    // https://svgwg.org/svg2-draft/styling.html#PresentationAttributes
    // The pattern and gradient elements take patternTransform and gradientTransform instead of the
    // plain transform presentation attribute.
    if (name == SVG::AttributeNames::transform
        && (tag_name == TagNames::pattern || tag_name == TagNames::linearGradient || tag_name == TagNames::radialGradient))
        return {};

    auto const* property = attribute_style_properties_by_name().get(name).value_or(nullptr);
    if (!property)
        return {};
    if (!property->supported_elements.is_empty() && !property->supported_elements.contains_slow(tag_name))
        return {};
    return property->id;
}

bool SVGElement::is_presentational_hint(Utf16FlyString const& name) const
{
    if (Base::is_presentational_hint(name))
        return true;

    return property_id_for_presentational_attribute(name, local_name()).has_value();
}

void SVGElement::apply_presentational_hints(Vector<CSS::StyleProperty>& properties) const
{
    Base::apply_presentational_hints(properties);
    properties.extend(presentation_attribute_style());
}

Vector<CSS::StyleProperty> const& SVGElement::presentation_attribute_style() const
{
    if (m_presentation_attribute_style.has_value())
        return *m_presentation_attribute_style;

    Vector<CSS::StyleProperty> presentation_attribute_style;
    auto const& tag_name = local_name();
    for (auto const& [name, value] : attribute_list()) {
        if (name.namespace_().has_value())
            continue;
        if (auto property_id = property_id_for_presentational_attribute(name.as_string(), tag_name); property_id.has_value()) {
            if (auto style_value = parse_presentation_attribute(*property_id, value))
                presentation_attribute_style.append({ .property_id = *property_id, .value = style_value.release_nonnull() });
        }
    }
    m_presentation_attribute_style = move(presentation_attribute_style);
    return *m_presentation_attribute_style;
}

namespace {

struct PresentationAttributeValueKey {
    CSS::PropertyID property_id;
    bool in_quirks_mode;
    u32 value_hash;
    Utf16String value;

    static u32 hash(CSS::PropertyID property_id, bool in_quirks_mode, u32 value_hash)
    {
        return pair_int_hash(value_hash, (to_underlying(property_id) << 1) | in_quirks_mode);
    }
};

struct PresentationAttributeValueKeyTraits : DefaultTraits<PresentationAttributeValueKey> {
    static unsigned hash(PresentationAttributeValueKey const& key) { return PresentationAttributeValueKey::hash(key.property_id, key.in_quirks_mode, key.value_hash); }
    static bool equals(PresentationAttributeValueKey const& a, PresentationAttributeValueKey const& b)
    {
        return a.property_id == b.property_id && a.in_quirks_mode == b.in_quirks_mode && a.value == b.value;
    }
};

}

static RefPtr<CSS::StyleValue const> style_value_for_svg_matrix(RustFFI::FfiSvgTransformMatrix const& matrix)
{
    // The transformation takes ownership of the six number values.
    Array<CSS::StyleValueFFI::StyleValueData const*, 6> parameters {
        CSS::StyleValueFFI::rust_style_value_create_number(matrix.a),
        CSS::StyleValueFFI::rust_style_value_create_number(matrix.b),
        CSS::StyleValueFFI::rust_style_value_create_number(matrix.c),
        CSS::StyleValueFFI::rust_style_value_create_number(matrix.d),
        CSS::StyleValueFFI::rust_style_value_create_number(matrix.e),
        CSS::StyleValueFFI::rust_style_value_create_number(matrix.f),
    };
    auto matrix_function = CSS::StyleValue::adopt_rust_style_value_data(CSS::StyleValueFFI::rust_style_value_create_transformation(to_underlying(CSS::PropertyID::Transform), static_cast<u8>(to_underlying(CSS::TransformFunction::Matrix)), parameters.data(), parameters.size()));
    return CSS::StyleValueList::create(CSS::StyleValueVector { matrix_function }, CSS::StyleValueList::Separator::Space);
}

static RefPtr<CSS::StyleValue const> parse_presentation_attribute_uncached(DOM::Document const& document, CSS::PropertyID property_id, Utf16View value)
{
    auto svg_input = [&] {
        return RustFFI::FfiUtf16View {
            .latin1 = value.has_latin1_storage() ? value.latin1_span().data() : nullptr,
            .utf16 = value.has_latin1_storage() ? nullptr : reinterpret_cast<u16 const*>(value.utf16_span().data()),
            .length = value.length_in_code_units(),
        };
    };

    // The d attribute is raw SVG path data. Avoid serializing and tokenizing it as a CSS path() function.
    if (property_id == CSS::PropertyID::D) {
        auto const* parsed = RustFFI::rust_parse_svg_path_presentation_attribute(svg_input());
        if (!parsed)
            return {};
        return CSS::StyleValue::adopt_rust_style_value_data(static_cast<CSS::StyleValueFFI::StyleValueData const*>(parsed));
    }

    // NB: The transform, gradientTransform, and patternTransform attributes use the SVG
    //     transform-list grammar (optional commas, unitless values, three-argument
    //     rotate), which the CSS transform property doesn't accept - so parse the SVG
    //     grammar and re-express the resulting matrix as a single-function transform
    //     list, the shape the CSS parser produces for the transform property.
    if (property_id == CSS::PropertyID::Transform) {
        RustFFI::FfiSvgTransformMatrix matrix;
        if (!RustFFI::rust_parse_svg_transform_matrix(svg_input(), &matrix))
            return {};
        return style_value_for_svg_matrix(matrix);
    }

    CSS::Parser::ParsingParams parsing_context { document, CSS::Parser::ParsingMode::SVGPresentationAttribute };
    return parse_css_value(parsing_context, value, property_id);
}

static Optional<double> parse_simple_svg_presentation_number(Utf16View value)
{
    auto const trimmed = value.trim_ascii_whitespace();
    auto const length = trimmed.length_in_code_units();
    if (length == 0 || length > 32)
        return {};
    char buffer[33];
    bool has_digit = false;
    bool has_dot = false;
    for (size_t i = 0; i < length; ++i) {
        u16 const ch = trimmed.code_unit_at(i);
        if (ch >= '0' && ch <= '9') {
            has_digit = true;
        } else if (ch == '.') {
            if (has_dot || i + 1 == length)
                return {};
            has_dot = true;
        } else if (ch == '-' || ch == '+') {
            if (i != 0)
                return {};
        } else {
            return {};
        }
        buffer[i] = static_cast<char>(ch);
    }
    if (!has_digit)
        return {};
    auto parsed = StringView { buffer, length }.to_number<double>();
    if (!parsed.has_value() || !isfinite(*parsed))
        return {};
    return parsed;
}

static RefPtr<CSS::StyleValue const> try_parse_simple_svg_translate(Utf16View value)
{
    auto const trimmed = value.trim_ascii_whitespace();
    // "translate(" is 10 code units, plus at least one digit and ')'.
    if (trimmed.length_in_code_units() < 12 || trimmed.code_unit_at(trimmed.length_in_code_units() - 1) != u')')
        return {};
    static constexpr StringView prefix = "translate("sv;
    for (size_t i = 0; i < prefix.length(); ++i) {
        if (trimmed.code_unit_at(i) != static_cast<u16>(prefix[i]))
            return {};
    }
    auto const args = trimmed.substring_view(prefix.length(), trimmed.length_in_code_units() - prefix.length() - 1).trim_ascii_whitespace();
    if (args.is_empty() || args.contains(u'(') || args.contains(u')'))
        return {};

    // Split on comma or ASCII whitespace into 1 or 2 plain numbers.
    size_t sep = 0;
    while (sep < args.length_in_code_units()) {
        u16 const ch = args.code_unit_at(sep);
        if (ch == u',' || ch == u' ' || ch == u'\t' || ch == u'\n' || ch == u'\r' || ch == u'\f')
            break;
        ++sep;
    }
    auto tx = parse_simple_svg_presentation_number(args.substring_view(0, sep));
    if (!tx.has_value())
        return {};
    double ty = 0.0;
    if (sep < args.length_in_code_units()) {
        auto rest = args.substring_view(sep).trim_ascii_whitespace();
        if (!rest.is_empty() && rest.code_unit_at(0) == u',')
            rest = rest.substring_view(1).trim_ascii_whitespace();
        if (rest.is_empty())
            return {};
        auto parsed_ty = parse_simple_svg_presentation_number(rest);
        if (!parsed_ty.has_value())
            return {};
        ty = *parsed_ty;
    }
    return style_value_for_svg_matrix({ 1.0f, 0.0f, 0.0f, 1.0f, static_cast<float>(*tx), static_cast<float>(ty) });
}

static bool is_simple_rgb_function(Utf16View value)
{
    auto const trimmed = value.trim_ascii_whitespace();
    auto const length = trimmed.length_in_code_units();
    if (length < 5 || trimmed.code_unit_at(length - 1) != u')')
        return false;
    size_t open_paren = 0;
    if (length >= 4 && trimmed.substring_view(0, 4).equals_ignoring_ascii_case("rgb("sv))
        open_paren = 3;
    else if (length >= 5 && trimmed.substring_view(0, 5).equals_ignoring_ascii_case("rgba("sv))
        open_paren = 4;
    else
        return false;
    return !trimmed.substring_view(open_paren + 1, length - open_paren - 2).contains(u'(');
}

static RefPtr<CSS::StyleValue const> try_parse_simple_svg_presentation_attribute(CSS::PropertyID property_id, Utf16View value)
{
    switch (property_id) {
    case CSS::PropertyID::X:
    case CSS::PropertyID::Y:
    case CSS::PropertyID::Cx:
    case CSS::PropertyID::Cy:
        if (auto number = parse_simple_svg_presentation_number(value); number.has_value() && AK::fabs(*number) < 1e7) {
            return CSS::LengthStyleValue::create(CSS::Length::make_px(*number));
        }
        return {};
    case CSS::PropertyID::Width:
    case CSS::PropertyID::Height:
    case CSS::PropertyID::R:
    case CSS::PropertyID::Rx:
    case CSS::PropertyID::Ry:
    case CSS::PropertyID::StrokeWidth:
        if (auto number = parse_simple_svg_presentation_number(value); number.has_value() && *number >= 0.0 && *number < 1e7) {
            return CSS::LengthStyleValue::create(CSS::Length::make_px(*number));
        }
        return {};
    case CSS::PropertyID::StrokeMiterlimit:
        if (auto number = parse_simple_svg_presentation_number(value); number.has_value() && *number >= 1.0)
            return CSS::NumberStyleValue::create(*number);
        return {};
    case CSS::PropertyID::Fill:
    case CSS::PropertyID::Stroke: {
        auto const trimmed = value.trim_ascii_whitespace();
        if (trimmed.equals_ignoring_ascii_case("none"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::None);
        if (trimmed.equals_ignoring_ascii_case("currentcolor"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Currentcolor);
        return {};
    }
    case CSS::PropertyID::FillRule:
    case CSS::PropertyID::ClipRule: {
        auto const trimmed = value.trim_ascii_whitespace();
        if (trimmed.equals_ignoring_ascii_case("nonzero"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Nonzero);
        if (trimmed.equals_ignoring_ascii_case("evenodd"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Evenodd);
        return {};
    }
    case CSS::PropertyID::StrokeLinecap: {
        auto const trimmed = value.trim_ascii_whitespace();
        if (trimmed.equals_ignoring_ascii_case("butt"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Butt);
        if (trimmed.equals_ignoring_ascii_case("round"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Round);
        if (trimmed.equals_ignoring_ascii_case("square"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Square);
        return {};
    }
    case CSS::PropertyID::StrokeLinejoin: {
        auto const trimmed = value.trim_ascii_whitespace();
        if (trimmed.equals_ignoring_ascii_case("miter"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Miter);
        if (trimmed.equals_ignoring_ascii_case("round"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Round);
        if (trimmed.equals_ignoring_ascii_case("bevel"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Bevel);
        return {};
    }
    case CSS::PropertyID::TextAnchor: {
        auto const trimmed = value.trim_ascii_whitespace();
        if (trimmed.equals_ignoring_ascii_case("start"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Start);
        if (trimmed.equals_ignoring_ascii_case("middle"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Middle);
        if (trimmed.equals_ignoring_ascii_case("end"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::End);
        return {};
    }
    case CSS::PropertyID::Visibility: {
        auto const trimmed = value.trim_ascii_whitespace();
        if (trimmed.equals_ignoring_ascii_case("visible"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Visible);
        if (trimmed.equals_ignoring_ascii_case("hidden"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Hidden);
        return {};
    }
    case CSS::PropertyID::PointerEvents: {
        auto const trimmed = value.trim_ascii_whitespace();
        if (trimmed.equals_ignoring_ascii_case("none"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::None);
        if (trimmed.equals_ignoring_ascii_case("auto"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::Auto);
        if (trimmed.equals_ignoring_ascii_case("all"sv))
            return CSS::KeywordStyleValue::create(CSS::Keyword::All);
        return {};
    }
    case CSS::PropertyID::Transform:
        return try_parse_simple_svg_translate(value);
    default:
        return {};
    }
}

// Every copy of an icon repeats its presentation attributes, and each copy that gets a style parses them. A value
// without a function in it, like a path's data and a transform list, parses the same in any document of the same
// mode, and a parsed value is immutable, so the copies share one.
RefPtr<CSS::StyleValue const> SVGElement::parse_presentation_attribute(CSS::PropertyID property_id, Utf16View value) const
{
    if (property_id != CSS::PropertyID::Transform) {
        if (auto fast = try_parse_simple_svg_presentation_attribute(property_id, value))
            return fast;
    }

    // OPTIMIZATION: Avoid hashing, copying, and thrashing the shared cache for large unique values (e.g. chart paths).
    size_t const max_cached_length = property_id == CSS::PropertyID::D ? 64 : 256;
    if (value.length_in_code_units() > max_cached_length)
        return parse_presentation_attribute_uncached(document(), property_id, value);

    if (property_id != CSS::PropertyID::D
        && property_id != CSS::PropertyID::Transform
        && value.contains(u'(')
        && !((property_id == CSS::PropertyID::Fill || property_id == CSS::PropertyID::Stroke) && is_simple_rgb_function(value))) {
        return parse_presentation_attribute_uncached(document(), property_id, value);
    }

    static NeverDestroyed<HashMap<PresentationAttributeValueKey, RefPtr<CSS::StyleValue const>, PresentationAttributeValueKeyTraits>> s_values;
    auto& values = *s_values;
    auto const in_quirks_mode = document().in_quirks_mode();
    auto const value_hash = value.hash();
    auto hash = PresentationAttributeValueKey::hash(property_id, in_quirks_mode, value_hash);
    if (auto it = values.find(hash, [&](auto const& entry) { return entry.key.property_id == property_id && entry.key.in_quirks_mode == in_quirks_mode && entry.key.value == value; }); it != values.end())
        return it->value;

    RefPtr<CSS::StyleValue const> parsed;
    if (property_id == CSS::PropertyID::Transform)
        parsed = try_parse_simple_svg_presentation_attribute(property_id, value);
    if (!parsed)
        parsed = parse_presentation_attribute_uncached(document(), property_id, value);
    // A page that generates its attributes would grow this without bound.
    if (values.size() >= 16384)
        values.clear();
    values.set({ property_id, in_quirks_mode, value_hash, Utf16String::from_utf16(value) }, parsed);
    return parsed;
}

void SVGElement::update_presentation_attribute_style(Utf16FlyString const& name, Optional<Utf16String> const& value, Optional<Utf16FlyString> const& namespace_)
{
    if (!m_presentation_attribute_style.has_value() || namespace_.has_value())
        return;

    auto property_id = property_id_for_presentational_attribute(name, local_name());
    if (!property_id.has_value())
        return;

    RefPtr<CSS::StyleValue const> style_value;
    if (value.has_value())
        style_value = parse_presentation_attribute(*property_id, *value);
    auto existing_index = m_presentation_attribute_style->find_first_index_if([&](auto const& property) {
        return property.property_id == *property_id;
    });
    if (style_value) {
        if (existing_index.has_value()) {
            if (*(*m_presentation_attribute_style)[*existing_index].value == *style_value)
                return;
            (*m_presentation_attribute_style)[*existing_index].value = style_value.release_nonnull();
        } else {
            m_presentation_attribute_style->append({ .property_id = *property_id, .value = style_value.release_nonnull() });
        }
    } else if (existing_index.has_value()) {
        m_presentation_attribute_style->remove(*existing_index);
    } else {
        return;
    }

    if (is_connected()) {
        document().flush_deferred_style_change_event();
        document().mark_svg_presentation_attribute_style_dirty(*this);
    }
}

void SVGElement::publish_presentation_attribute_style()
{
    document().flush_deferred_style_change_event();
    (void)CSS::StyleComputer::collect_presentational_hint_properties({ *this });
}

bool SVGElement::should_include_in_accessibility_tree() const
{
    bool has_title_or_desc = false;
    // Whether the element has a role token decides inclusion, so the name-dependent landmark check doesn't apply
    // here. It computes the accessible name, and computing that asks for this element's default role, which depends
    // on this check — so applying it here would recurse until the stack overflows.
    auto role = role_from_role_value(this->role(), RoleSource::DefaultSemantics);
    for_each_child_of_type<SVGElement>([&has_title_or_desc](auto& child) {
        if ((is<SVGTitleElement>(child) || is<SVGDescElement>(child)) && !child.text_content()->utf16_view().trim_ascii_whitespace().is_empty()) {
            has_title_or_desc = true;
            return IterationDecision::Break;
        }
        return IterationDecision::Continue;
    });
    // https://w3c.github.io/svg-aam/#include_elements
    // TODO: Add support for the SVG tabindex attribute, and include a check for it here.
    return has_title_or_desc
        || (aria_label().has_value() && !aria_label()->utf16_view().trim_ascii_whitespace().is_empty())
        || (aria_labelled_by().has_value() && !aria_labelled_by()->utf16_view().trim_ascii_whitespace().is_empty())
        || (aria_described_by().has_value() && !aria_described_by()->utf16_view().trim_ascii_whitespace().is_empty())
        || (role.has_value() && ARIA::is_abstract_role(role.value()) && role != ARIA::Role::none && role != ARIA::Role::presentation);
}

Optional<ARIA::Role> SVGElement::default_role() const
{
    // https://w3c.github.io/svg-aam/#mapping_role_table
    if (local_name() == TagNames::a && (has_attribute(SVG::AttributeNames::href) || has_attribute(AttributeNames::xlink_href)))
        return ARIA::Role::link;
    if (local_name().is_one_of(TagNames::foreignObject, TagNames::g)
        && should_include_in_accessibility_tree())
        return ARIA::Role::group;
    if (local_name() == TagNames::image && should_include_in_accessibility_tree())
        return ARIA::Role::image;
    if (local_name() == TagNames::circle && should_include_in_accessibility_tree())
        return ARIA::Role::graphicssymbol;
    if (local_name().is_one_of(TagNames::ellipse, TagNames::path, TagNames::polygon, TagNames::polyline)
        && should_include_in_accessibility_tree())
        return ARIA::Role::graphicssymbol;
    return ARIA::Role::generic;
}

void SVGElement::visit_edges(Cell::Visitor& visitor)
{
    Base::visit_edges(visitor);
}

void SVGElement::attribute_changed(Utf16FlyString const& local_name, Optional<Utf16String> const& old_value, Optional<Utf16String> const& value, Optional<Utf16FlyString> const& namespace_)
{
    Base::attribute_changed(local_name, old_value, value, namespace_);
    HTMLOrSVGOrMathMLElement::attribute_changed(local_name, old_value, value, namespace_);

    // https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-attributes:concept-element-attributes-change-ext
    // 1. If namespace is not null, or localName is not the name of an event handler content attribute on element, then return.
    if (!namespace_.has_value() && local_name.view().starts_with(u"on"sv))
        element_event_handler_attribute_changed(local_name, value);

    // NB: The elements that fit their content into a viewport lay it out by their viewBox and preserveAspectRatio.
    if (local_name.is_one_of(AttributeNames::viewBox, AttributeNames::preserveAspectRatio) && !namespace_.has_value())
        set_needs_layout_update(DOM::SetNeedsLayoutReason::SVGViewBoxChange);

    // NB: The boxes that reference a <mask>, <clipPath> or <marker> are laid out by its area and coordinate systems.
    if ((is<SVGMaskElement>(*this) && local_name.is_one_of(AttributeNames::maskUnits, AttributeNames::maskContentUnits, AttributeNames::x, AttributeNames::y, AttributeNames::width, AttributeNames::height))
        || (is<SVGClipPathElement>(*this) && local_name == AttributeNames::clipPathUnits)
        || (is_svg_marker_element() && local_name.is_one_of(AttributeNames::markerWidth, AttributeNames::markerHeight, AttributeNames::markerUnits, AttributeNames::refX, AttributeNames::refY, AttributeNames::orient, AttributeNames::viewBox, AttributeNames::preserveAspectRatio)))
        mark_resource_box_referencing_elements_for_layout_update();

    if (old_value != value) {
        update_presentation_attribute_style(local_name, value, namespace_);
        invalidate_element_instances(ElementInstancesToInvalidate::All);
        update_use_elements_that_reference_this();
        if (is_connected())
            note_svg_paint_resource_description_may_have_changed();
    }
}

static bool is_svg_paint_resource_root(SVGElement const& element)
{
    return is<SVGGradientElement>(element) || is<SVGPatternElement>(element) || is<SVGFilterElement>(element);
}

static void refresh_is_inside_svg_paint_resource_subtree(SVGElement& root)
{
    auto compute_for = [](SVGElement const& element) {
        if (is_svg_paint_resource_root(element))
            return true;
        if (auto const* svg_parent = as_if<SVGElement>(element.parent_element().ptr()))
            return svg_parent->is_inside_svg_paint_resource();
        return false;
    };
    root.set_is_inside_svg_paint_resource(compute_for(root));
    root.for_each_in_subtree_of_type<SVGElement>([&](SVGElement& descendant) {
        descendant.set_is_inside_svg_paint_resource(compute_for(descendant));
        return TraversalDecision::Continue;
    });
}

bool SVGElement::describes_svg_paint_resource() const
{
    if (!document().has_svg_paint_resource_element())
        return false;
    if (is_connected())
        return is_inside_svg_paint_resource();
    for (auto const* element = this; element; element = as_if<SVGElement>(element->parent_element().ptr())) {
        if (is_svg_paint_resource_root(*element))
            return true;
    }
    return false;
}

void SVGElement::set_referenced_marker_ids(Array<Utf16FlyString, 3> const& ids)
{
    if (!rare_data() && ids == Array<Utf16FlyString, 3> {})
        return;
    auto& previous = static_cast<RareData&>(ensure_rare_data()).referenced_marker_ids;
    if (ids != previous) {
        document().update_svg_marker_references({}, *this, previous, ids);
        previous = ids;
    }
}

bool SVGElement::is_resource_element() const
{
    return is_svg_marker_element() || is_svg_gradient_element() || is_svg_pattern_element() || is_svg_clip_path_element() || is_svg_mask_element() || is_svg_filter_element();
}

bool SVGElement::is_referenceable_in_display_none_subtree() const
{
    if (is_svg_geometry_element() && id().has_value())
        return true;
    for (auto const* element = this; element; element = as_if<SVGElement>(element->parent_or_shadow_host_element())) {
        if (element->is_resource_element())
            return true;
    }
    return false;
}

void SVGElement::note_svg_paint_resource_description_may_have_changed()
{
    if (describes_svg_paint_resource())
        document().note_svg_paint_resources_changed();
}

void SVGElement::moved_from(IsSubtreeRoot is_subtree_root, GC::Ptr<Node> old_ancestor)
{
    Base::moved_from(is_subtree_root, old_ancestor);
    bool was_inside = is_inside_svg_paint_resource();
    if (document().has_svg_paint_resource_element() && is_subtree_root == IsSubtreeRoot::Yes)
        refresh_is_inside_svg_paint_resource_subtree(*this);
    auto const* old_svg_ancestor = as_if<SVGElement>(old_ancestor.ptr());
    if (was_inside || describes_svg_paint_resource() || (old_svg_ancestor && old_svg_ancestor->describes_svg_paint_resource()))
        document().note_svg_paint_resources_changed();
}

void SVGElement::adopted_from(DOM::Document& old_document)
{
    Base::adopted_from(old_document);
    m_presentation_attribute_style.clear();
    if (is_svg_paint_resource_root(*this))
        document().set_has_svg_paint_resource_element();
}

WebIDL::ExceptionOr<void> SVGElement::cloned(DOM::Node& copy, bool clone_children) const
{
    TRY(Base::cloned(copy, clone_children));
    TRY(HTMLOrSVGOrMathMLElement::cloned(copy, clone_children));
    return {};
}

void SVGElement::inserted()
{
    Base::inserted();
    HTMLOrSVGOrMathMLElement::inserted();

    bool inside_paint_resource = is_svg_paint_resource_root(*this);
    if (inside_paint_resource) {
        document().set_has_svg_paint_resource_element();
    } else if (document().has_svg_paint_resource_element()) {
        if (auto const* svg_parent = as_if<SVGElement>(parent_element().ptr()))
            inside_paint_resource = svg_parent->is_inside_svg_paint_resource();
    }
    set_is_inside_svg_paint_resource(inside_paint_resource);

    update_use_elements_that_reference_this();
    note_svg_paint_resource_description_may_have_changed();
}

void SVGElement::children_changed(ChildrenChangedMetadata const& metadata)
{
    Base::children_changed(metadata);

    invalidate_element_instances(ElementInstancesToInvalidate::All);
    update_use_elements_that_reference_this();
    note_svg_paint_resource_description_may_have_changed();
}

bool SVGElement::is_use_element_shadow_root(DOM::Node const& node)
{
    auto const* shadow_root = as_if<DOM::ShadowRoot>(node);
    return shadow_root && is<SVGUseElement>(shadow_root->host());
}

void SVGElement::update_use_elements_that_reference_this()
{
    if (document().svg_use_elements().is_empty() || !is_connected() || !id().has_value() || is<SVGUseElement>(this) || is_use_element_shadow_root(root()))
        return;

    for (auto& use_element : document().svg_use_elements()) {
        if (&use_element.root() != &root())
            continue;
        if (document().readiness() != HTML::DocumentReadyState::Loading)
            use_element.svg_element_changed(*this);
        else
            use_element.svg_element_changed_before_parsing_complete(*this);
    }
}

void SVGElement::invalidate_element_instances(ElementInstancesToInvalidate element_instances_to_invalidate)
{
    auto* data = static_cast<RareData*>(rare_data());
    if (!data)
        return;

    GC::RootVector<GC::Ref<SVGElement>> invalidated_element_instances;
    for (auto& element_instance : data->element_instances) {
        if (element_instances_to_invalidate == ElementInstancesToInvalidate::All || element_instance.shadow_including_root().is_document())
            invalidated_element_instances.append(element_instance);
    }

    for (auto& element_instance : invalidated_element_instances) {
        data->element_instances.remove(element_instance);
        static_cast<RareData&>(*element_instance->rare_data()).corresponding_element = nullptr;
        auto* shadow_root = as_if<DOM::ShadowRoot>(element_instance->root());
        if (auto* use_element = shadow_root ? as_if<SVGUseElement>(shadow_root->host()) : nullptr)
            use_element->element_instance_changed({});
    }
}

void SVGElement::removed_from(IsSubtreeRoot is_subtree_root, Node* old_ancestor, Node& old_root)
{
    Base::removed_from(is_subtree_root, old_ancestor, old_root);
    set_referenced_marker_ids({});
    note_svg_paint_resource_description_may_have_changed();
    set_is_inside_svg_paint_resource(is_svg_paint_resource_root(*this));

    if (auto* data = static_cast<RareData*>(rare_data()); data && data->corresponding_element && !is_use_element_shadow_root(root())) {
        static_cast<RareData&>(*data->corresponding_element->rare_data()).element_instances.remove(*this);
        data->corresponding_element = nullptr;
    }

    // If this element is in a shadow root hosted by a use element,
    // it already represents a clone and is not itself referenced.
    // NB: We check both old_root (for when the element is removed from the shadow tree directly)
    //     and root() (for when the use element host is removed from the document).
    if (is_use_element_shadow_root(old_root) || is_use_element_shadow_root(root()))
        return;

    if (!root().is_shadow_root())
        remove_from_use_element_that_reference_this(old_root);
    invalidate_element_instances(ElementInstancesToInvalidate::InDocument);

    // A <mask>, <clipPath>, or <pattern> referenced via url(#id) is laid out as a resource box attached to the
    // referencing element's layout subtree. So it outlives this element's own DOM node. Rebuild those referencing
    // subtrees while this element is still alive — so the stale resource boxes are dropped before this node is
    // collected.
    mark_resource_box_referencing_elements_for_layout_tree_update();

    // References that resolve during display list recording (e.g. gradient or filter url(#id) references) don't
    // build resource boxes, so there may be no layout invalidation to trigger re-recording. Request it explicitly
    // to drop the visual effects of the removed element.
    if (id().has_value())
        document().set_needs_repaint(Badge<SVGElement> {}, InvalidateDisplayList::PaintCommands);
}

void SVGElement::register_resource_box_referencing_element(Badge<DOM::CommitMessages>, DOM::Element& referencing_element)
{
    m_resource_box_referencing_elements.remove_all_matching([&](auto& weak_element) {
        return !weak_element || weak_element == &referencing_element;
    });
    m_resource_box_referencing_elements.append(referencing_element);
}

void SVGElement::mark_resource_box_referencing_elements_for_layout_tree_update()
{
    for (auto& weak_referencing_element : m_resource_box_referencing_elements) {
        if (auto referencing_element = weak_referencing_element.ptr())
            referencing_element->set_needs_layout_tree_update(true, DOM::SetNeedsLayoutTreeUpdateReason::SVGResourceElementRemoved);
    }
    m_resource_box_referencing_elements.clear();
}

void SVGElement::mark_resource_box_referencing_elements_for_content_change()
{
    m_resource_box_referencing_elements.remove_all_matching([](auto& weak_element) { return !weak_element; });
    for (auto& weak_referencing_element : m_resource_box_referencing_elements)
        weak_referencing_element->set_needs_layout_tree_update(true, DOM::SetNeedsLayoutTreeUpdateReason::SVGResourceContentChange);
}

void SVGElement::update_boxes_clipped_by_enclosing_clip_path_after_style_change(Layout::BegunRead const& read, CSS::InstalledStyle const& old_style, CSS::InstalledStyle const& new_style)
{
    auto const* old_groups = old_style.groups();
    auto const* new_groups = new_style.groups();
    if (!old_groups || !new_groups)
        return;
    auto visibility = [](auto const* groups) { return CSS::visibility_from_inherited_bits(CSS::style_record_inherited_values(groups).bits); };
    auto clip_rule = [](auto const* groups) { return CSS::style_record_group<CSS::ComputedValues::InheritedSVGValues>(groups).clip_rule; };
    if (visibility(old_groups) == visibility(new_groups) && clip_rule(old_groups) == clip_rule(new_groups))
        return;
    for (DOM::Node* node = this; node && node->is_svg_element(); node = node->parent()) {
        auto* clip_path = as_if<SVGClipPathElement>(*node);
        if (!clip_path)
            continue;
        for (auto& weak_referencing_element : clip_path->m_resource_box_referencing_elements) {
            if (auto referencing_element = weak_referencing_element.ptr())
                document().schedule_accumulated_visual_context_update(read, *referencing_element, DOM::Document::AccumulatedVisualContextUpdateScope::Structure);
        }
    }
}

void SVGElement::mark_resource_box_referencing_elements_for_layout_update()
{
    m_resource_box_referencing_elements.remove_all_matching([](auto& weak_element) { return !weak_element; });
    for (auto& weak_referencing_element : m_resource_box_referencing_elements)
        weak_referencing_element->set_needs_layout_update(DOM::SetNeedsLayoutReason::SVGResourceElementAttributeChange);
}

void SVGElement::remove_from_use_element_that_reference_this(DOM::Node const& old_root)
{
    if (document().svg_use_elements().is_empty() || is<SVGUseElement>(this) || !id().has_value()) {
        return;
    }

    for (auto& use_element : document().svg_use_elements()) {
        if (&use_element.root() != &old_root)
            continue;
        use_element.svg_element_removed(*this);
    }
}

void SVGElement::publish_svg_attribute_facts()
{
    // An element that has not been named by the style tree yet publishes when it is: its style node is what the
    // publication is keyed by.
    if (style_node_id() != 0)
        Layout::publish_svg_attribute_facts(*this);
}

// https://svgwg.org/svg2-draft/types.html#__svg__SVGElement__ownerSVGElement
GC::Ptr<SVGSVGElement> SVGElement::owner_svg_element()
{
    // The ownerSVGElement IDL attribute represents the nearest ancestor ‘svg’ element.
    // On getting ownerSVGElement, the nearest ancestor ‘svg’ element is returned;
    // if the current element is the outermost svg element, then null is returned.
    if (is_svg_svg_element()) {
        auto const* parent = this->parent();

        if (!parent)
            return nullptr;

        if (is<SVGForeignObjectElement>(parent))
            return nullptr;

        // NB: A shadow root belonging to a use element is the only non-SVG parent node for which we are not the
        //     outermost svg element.
        if (auto const* shadow_root = as_if<DOM::ShadowRoot>(parent)) {
            if (!is<SVGUseElement>(shadow_root->host()))
                return nullptr;
        } else if (!is<SVGElement>(parent)) {
            return nullptr;
        }
    }

    for (auto* element = parent_or_shadow_host_element(); element; element = element->parent_or_shadow_host_element()) {
        if (auto* svg_element = as_if<SVGSVGElement>(element))
            return svg_element;
    }

    return nullptr;
}

// https://svgwg.org/svg2-draft/struct.html#TermOutermostSVGElement
GC::Ptr<SVGSVGElement> SVGElement::outermost_svg_element()
{
    // The furthest ‘svg’ ancestor element that remains in the current SVG document fragment.
    GC::Ptr<SVGSVGElement> outermost_svg_element = as_if<SVGSVGElement>(*this);
    for (auto ancestor = owner_svg_element(); ancestor; ancestor = ancestor->owner_svg_element())
        outermost_svg_element = ancestor;
    return outermost_svg_element;
}

// https://svgwg.org/svg2-draft/types.html#__svg__SVGElement__viewportElement
GC::Ptr<SVGElement> SVGElement::viewport_element()
{
    for (auto* node = parent(); node; node = node->parent_or_shadow_host()) {
        // https://svgwg.org/svg2-draft/coords.html#EstablishingANewSVGViewport
        // The following elements establish new SVG viewports:
        // - The ‘svg’ element
        // - A ‘symbol’ element that is instanced by a ‘use’ element.
        if (is<SVGSVGElement>(*node) || is<SVGSymbolElement>(*node)) {
            return static_cast<SVGElement*>(node);
        }
    }
    return nullptr;
}

Gfx::Size<double> SVGElement::viewport_size_for_percentage_resolution(Layout::BegunRead const& read)
{
    auto committed_geometry = [&](SVGElement const& element) -> Optional<Layout::RustFFI::SvgGeometry> {
        // NB: A disconnected element may have stale layout objects from before it was removed.
        auto const* layout_node = element.is_connected() ? element.layout_node(read) : nullptr;
        if (!layout_node)
            return {};
        return Painting::svg_geometry(*layout_node);
    };

    // NB: Layout committed the SVG viewport that a rendered element's own lengths resolve against. An outermost svg
    //     element resolves against its own size, irrespective of its viewBox.
    if (auto geometry = committed_geometry(*this); geometry.has_value())
        return geometry->viewport_user_rect.size().to_type<double>();

    // An element without geometry resolves against the SVG viewport that its nearest svg ancestor establishes.
    auto viewport_element = owner_svg_element();
    if (!viewport_element)
        return {};
    if (auto geometry = committed_geometry(*viewport_element); geometry.has_value() && geometry->establishes_viewport)
        return geometry->established_viewport_user_rect.size().to_type<double>();
    if (auto view_box = viewport_element->active_view_box(); view_box.has_value() && view_box->width > 0 && view_box->height > 0)
        return { view_box->width, view_box->height };
    return {};
}

}
