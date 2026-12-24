#include <QtWidgets/QApplication>
#include <QtQuickTest/quicktest.h>
#include <QtQml/QQmlContext>
#include <QtQml/QQmlEngine>

class NativeMenuTest : public QObject
{
    Q_OBJECT
public:
    Q_INVOKABLE bool activate(QObject *item)
    {
        return QMetaObject::invokeMethod(item, "activate", Qt::DirectConnection);
    }

public slots:
    void qmlEngineAvailable(QQmlEngine *engine)
    {
        engine->rootContext()->setContextProperty("nativeMenuTest", this);
    }
};

int main(int argc, char **argv)
{
    // Desktop theme plugins (qt5ct, qt6ct) can crash inside QMenu here and have no
    // bearing on what is tested. Must happen before QApplication loads them.
    qunsetenv("QT_QPA_PLATFORMTHEME");
    qunsetenv("QT_STYLE_OVERRIDE");
    // The style the app sets in main.rs. The platform default would test controls it
    // never shows: on Windows those are native ones, whose scroll bars behave differently.
    qputenv("QT_QUICK_CONTROLS_STYLE", "Basic");
    // Qt.labs.platform uses Widgets menus on platforms without native menus.
    QApplication app(argc, argv);
    NativeMenuTest setup;
    return quick_test_main_with_setup(argc, argv, "aoproxy", nullptr, &setup);
}

#include "qml_tests.moc"
