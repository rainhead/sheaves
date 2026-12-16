<?php

namespace KimaiPlugin\SheavesBundle;

use App\Plugin\PluginInterface;
use KimaiPlugin\SheavesBundle\EventSubscriber\CreateIdSubscriber;
use KimaiPlugin\SheavesBundle\EventSubscriber\MetaFieldSubscriber;
use Symfony\Component\DependencyInjection\ContainerBuilder;
use Symfony\Component\DependencyInjection\Loader\Configurator\ContainerConfigurator;
use Symfony\Component\HttpKernel\Bundle\AbstractBundle;

/** What Sheaves needs from its Kimai server that Kimai doesn't offer itself. */
final class SheavesBundle extends AbstractBundle implements PluginInterface
{
    public function loadExtension(array $config, ContainerConfigurator $container, ContainerBuilder $builder): void
    {
        $services = $container->services();
        $services->set(MetaFieldSubscriber::class)->autoconfigure();
        $services->set(CreateIdSubscriber::class)->autowire()->autoconfigure();
    }
}
